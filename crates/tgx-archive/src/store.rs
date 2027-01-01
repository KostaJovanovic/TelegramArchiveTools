//! The SQLite store: chats, topics, messages, versions, blobs, participants,
//! runs.
//!
//! Everything here takes values — a serialised message map, a file id, a
//! timestamp — and nothing here knows what Telegram is. That is what lets
//! `tgx-parity`'s archive leg merge a real Desktop export into a store twice
//! and read Desktop's own bytes back out with no connection.
//!
//! **Every method is `async` because libsql's API is**, not because anything
//! here is concurrent. There is one connection and one caller.

use libsql::params;
use libsql::params::IntoParams;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The extension a chat's archive takes.
///
/// **One database per chat**, named after the chat — `Dev Team.sqlite` beside
/// `Mum.sqlite` — so the only part of the name this crate gets to decide is the
/// suffix. It was the whole name, `telegram.sqlite`, back when one file held
/// every chat exported into a folder: convenient to open, and a single file
/// holding several people's conversations, which is not what someone exporting
/// one chat asked to produce or to hand on.
///
/// Which chat a file belongs to is still recorded *inside* it — every table is
/// keyed by `chat_id` — so nothing about the schema changed, and a file that
/// somehow ends up holding two chats is readable rather than corrupt. See
/// [`Store::holds_another_chat`], which is how the exporter keeps that from
/// happening quietly.
pub const FILE_EXT: &str = "sqlite";

/// Bumped only when the shape below changes in a way another build would
/// misread. A build refuses a file it does not know rather than guessing.
pub const SCHEMA_VERSION: i64 = 1;

/// The largest file that goes *into* the database.
///
/// **Not SQLite's ceiling**, which is 1 GB. The bytes are read whole into a
/// `Vec<u8>` and handed to libsql as another owned value, so the peak is twice
/// the file — and the machine on the other end of that is a laptop exporting
/// somebody's holiday videos. The folder export's own `size_limit_mb` is the
/// real limit and defaults to 20 MB; this exists for the run that sets it to
/// unlimited, so one 3 GB file cannot take the export down with it. Over this
/// the `media` row is still written, so the attachment is recorded rather than
/// silently forgotten, and the bytes stay in the folder.
pub const MAX_BLOB: i64 = 256 * 1024 * 1024;

/// How long to wait for another process holding the write lock.
///
/// The window and the `tgx` CLI can both be pointed at one export root, and
/// this project has made the two-writers mistake before — a second
/// `SqliteSession` opened on a file the first was still writing. With no busy
/// timeout the loser of that race does not wait; it fails instantly with
/// `SQLITE_BUSY`, in the middle of somebody's export.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Keys a later run may overwrite on a message it has already stored.
///
/// **Short on purpose.** Everything else — who sent it, what it replied to,
/// which files hang off it — is a fact about a message that happened, and a
/// re-read that rewrote those would let a converter change history.
///
/// Four of these (`views`, `forwards`, `replies_count`, `pinned`) are keys the
/// converter does not write yet. They are listed anyway because `order.rs`
/// already ranks them, and the day one starts being emitted is not the day
/// anybody will remember this list exists.
pub const VOLATILE: &[&str] = &[
    "edited",
    "edited_unixtime",
    "text",
    "text_entities",
    "reactions",
    "views",
    "forwards",
    "replies_count",
    "pinned",
    "poll",
];

/// Media keys that may hold one of Desktop's "not saved" sentences
/// ([`tgx_format::placeholder`]), each with the key recording its size.
///
/// A stored placeholder is not history to be preserved — it is a record that
/// the run declined to fetch something, and the moment a later run does fetch
/// it, the placeholder is simply wrong. So these keys are replaceable **only
/// when what is stored is a placeholder**; a real path is never overwritten,
/// which is what keeps a media replacement on an edited message from rewriting
/// what the message originally carried.
///
/// Without this, raising the size limit and re-syncing puts the bytes in
/// `blobs` and leaves the payload still saying the file was too large.
///
/// **The size follows the key it describes.** It is a number, so it can never
/// be a placeholder itself — `file_size` and `photo_file_size` were once listed
/// here as keys of their own and could never match. The planner writes the
/// same size whether or not the file was saved, so carrying it usually
/// changes nothing; it is carried anyway because an earlier planner wrote
/// `thumbnail_file_size` only beside a saved thumbnail, and a placeholder
/// stored by one of those would otherwise gain a path and never its size. A
/// fresh payload without the size leaves the stored one alone.
const MEDIA_KEYS: &[(&str, &str)] = &[
    ("file", "file_size"),
    ("photo", "photo_file_size"),
    ("thumbnail", "thumbnail_file_size"),
];

/// Keys an earlier converter did not write, which a re-read adds to a stored
/// message that lacks them: what was sent was there all along. One already
/// stored is never touched.
const ADDED_LATER: &[&str] = &[
    "contact_information",
    "location_information",
    "place_name",
    "address",
    "dice_emoji",
    "dice_value",
];

/// A chat with no topics, and a forum's General topic, are both id 1 — mirrors
/// `tgx_media::topics::GENERAL_TOPIC_ID`, which this layer may not depend on.
/// Only ever the value *inserted* when the caller could not resolve a topic;
/// see [`Store::merge`] for why it never overwrites one.
const NO_TOPIC: i64 = 1;

/// People's profile pictures: whose, which, and which one they wear now. The
/// bytes are in `blobs`, kind [`USERPIC_KIND`], keyed by Telegram's photo id.
///
/// **Added beside [`SCHEMA`], not in it, and without a version bump.** An
/// extra table is invisible to a build that does not know it — every query
/// here names its tables — so a file that has one still opens in every earlier
/// build, where a bump would lock them all out of it. `ensure_schema` creates
/// it in a file of either age; a reader of a file no writer has opened since
/// asks [`Store::has_userpics`] first.
///
/// `date` is when the person set the picture, and only a pass over their whole
/// photo history learns it — which is also how a sync knows that pass is done.
/// `current` is 1 on the picture the last run saw them wearing.
const USERPICS: &str = "\
CREATE TABLE IF NOT EXISTS userpics (chat_id INTEGER NOT NULL, peer TEXT NOT NULL,
                                     photo_id INTEGER NOT NULL, date INTEGER,
                                     current INTEGER NOT NULL DEFAULT 0,
                                     first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
                                     PRIMARY KEY (chat_id, peer, photo_id));
";

/// The `blobs.kind` a profile picture is stored under.
pub const USERPIC_KIND: &str = "userpics";

/// The links of `src` whose role in this file is another file's, filed under a
/// role of their own as [`Store::link_media`] would. Run after the plain copy,
/// which leaves those out; without them their bytes come across unreachable.
const OTHER_FILES: &str = "\
INSERT OR IGNORE INTO main.media (chat_id, message_id, role, file_id, kind, path)
SELECT s.chat_id, s.message_id, s.role || ':' || s.kind || ':' || s.file_id,
       s.file_id, s.kind, s.path
  FROM src.media s
 WHERE s.chat_id = ?1 AND NOT EXISTS
       (SELECT 1 FROM main.media m WHERE m.chat_id = s.chat_id AND m.message_id = s.message_id
           AND m.file_id = s.file_id AND m.kind = s.kind)";

const SCHEMA: &str = "\
CREATE TABLE chats (id INTEGER PRIMARY KEY, title TEXT NOT NULL, type TEXT NOT NULL,
                    first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL);

CREATE TABLE topics (chat_id INTEGER NOT NULL, id INTEGER NOT NULL, title TEXT NOT NULL,
                     head TEXT NOT NULL,
                     first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
                     PRIMARY KEY (chat_id, id));

CREATE TABLE messages (chat_id INTEGER NOT NULL, id INTEGER NOT NULL, topic_id INTEGER NOT NULL,
                       payload TEXT NOT NULL,
                       type TEXT NOT NULL, date_unixtime INTEGER NOT NULL, from_id TEXT,
                       version INTEGER NOT NULL DEFAULT 1,
                       first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
                       deleted_seen INTEGER,
                       PRIMARY KEY (chat_id, id));
CREATE INDEX messages_topic ON messages (chat_id, topic_id, id);
CREATE INDEX messages_date  ON messages (chat_id, date_unixtime);
CREATE INDEX messages_from  ON messages (chat_id, from_id);

CREATE TABLE versions (chat_id INTEGER NOT NULL, id INTEGER NOT NULL, version INTEGER NOT NULL,
                       payload TEXT NOT NULL, seen INTEGER NOT NULL,
                       PRIMARY KEY (chat_id, id, version));

CREATE TABLE blobs (file_id INTEGER NOT NULL, kind TEXT NOT NULL, mime TEXT NOT NULL,
                    file_name TEXT, size INTEGER NOT NULL, bytes BLOB NOT NULL,
                    first_seen INTEGER NOT NULL,
                    PRIMARY KEY (file_id, kind));

CREATE TABLE thumbs (file_id INTEGER NOT NULL, kind TEXT NOT NULL, bytes BLOB NOT NULL,
                     PRIMARY KEY (file_id, kind));

CREATE TABLE media (chat_id INTEGER NOT NULL, message_id INTEGER NOT NULL, role TEXT NOT NULL,
                    file_id INTEGER NOT NULL, kind TEXT NOT NULL, path TEXT NOT NULL,
                    PRIMARY KEY (chat_id, message_id, role));

CREATE TABLE participants (chat_id INTEGER NOT NULL, peer TEXT NOT NULL, info TEXT NOT NULL,
                           first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
                           PRIMARY KEY (chat_id, peer));

CREATE TABLE runs (id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL,
                   started INTEGER NOT NULL, finished INTEGER, mode TEXT NOT NULL,
                   root TEXT,
                   new INTEGER NOT NULL DEFAULT 0, changed INTEGER NOT NULL DEFAULT 0,
                   deleted INTEGER NOT NULL DEFAULT 0, blobs_added INTEGER NOT NULL DEFAULT 0,
                   reached_end INTEGER NOT NULL DEFAULT 0, settings TEXT NOT NULL);
";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database: {0}")]
    Sql(#[from] libsql::Error),
    #[error("database payload: {0}")]
    Json(#[from] serde_json::Error),
    #[error("database file: {0}")]
    Io(#[from] std::io::Error),
    /// A file written by a different build of this program.
    ///
    /// Refused in **both** directions. A newer file read by an older build is
    /// the obvious hazard; an older file silently upgraded by a newer one is
    /// the worse one, because the other machine can then no longer open the
    /// export that was just made on this one.
    #[error(
        "this .sqlite is schema version {found}, this build understands {wanted} — use the \
         build that wrote it, or export to a different folder"
    )]
    Schema { found: i64, wanted: i64 },
    #[error("file {file_id} is {size} bytes, over the database's blob ceiling")]
    TooLarge { file_id: i64, size: i64 },
}

/// What [`Store::merge`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merge {
    /// Not in the database before this call.
    Inserted,
    /// Byte-identical to what was already there.
    Unchanged,
    /// Different; what was there has been kept in `versions`.
    Changed { previous_version: i64 },
}

/// One profile picture, as [`Store::userpics_of`] reads it. The bytes are
/// `Store::blob(photo_id, USERPIC_KIND)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Userpic {
    /// `"user1234"`, the shape a message's `from_id` carries.
    pub peer: String,
    pub photo_id: i64,
    /// When they set it, unix seconds; known only from a history pass.
    pub date: Option<i64>,
    pub current: bool,
    pub size: i64,
}

/// One chat a database records, as [`Store::chats_in`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatEntry {
    pub id: i64,
    pub title: String,
    /// When the last run that read to the end finished, unix seconds. `None`
    /// for a chat no run has finished.
    pub synced: Option<i64>,
}

/// What [`Store::absorb`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Absorbed {
    /// Messages only the other file held.
    pub added: i64,
    /// Of those, marked deleted: a full read of this file's went past them
    /// later and did not see them.
    pub found_deleted: i64,
    /// Messages both held whose histories were joined into one.
    pub joined: i64,
    /// Messages, media rows and stored files of the chat in the other file
    /// that this one still lacks — 0, or the fold did not do what it says.
    pub lacking: i64,
}

/// One chat with its size, as [`Store::chat_summaries`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatSummary {
    pub id: i64,
    pub title: String,
    /// Desktop's `type` string: `private_supergroup`, `personal_chat`, …
    pub kind: String,
    /// Every stored message, deleted ones included.
    pub messages: i64,
}

/// One message as the database holds it.
#[derive(Debug, Clone)]
pub struct StoredMessage {
    pub id: i64,
    pub topic_id: i64,
    pub payload: Map<String, Value>,
    pub version: i64,
    /// `None` while Telegram still returns it.
    pub deleted_seen: Option<i64>,
}

/// One superseded payload of a message, as [`Store::versions_of`] reads it.
#[derive(Debug, Clone)]
pub struct StoredVersion {
    /// 1 for the payload first stored, counting up. The message's current
    /// payload is `StoredMessage::version`, one past the last of these.
    pub version: i64,
    pub payload: Map<String, Value>,
    /// When a run found the message different and kept this one aside, unix
    /// seconds — the date this version **stopped** being current.
    pub seen: i64,
}

/// One file a message points at, as [`Store::media_of`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaEntry {
    pub role: String,
    pub file_id: i64,
    pub kind: String,
    /// The name the folder export used, or would have, relative to the topic
    /// folder — `photos/photo_1@18-12-2025_16-00-00.jpg`.
    pub path: String,
    /// The name Telegram gave the file, when it had one. Photos have none.
    pub file_name: Option<String>,
    /// `None` when the bytes are not in the database: over [`MAX_BLOB`], or a
    /// run that recorded the link and failed to read the file back.
    pub size: Option<i64>,
}

/// One message [`Store::search`] matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub id: i64,
    pub topic_id: i64,
    /// The payload's own `date`, Desktop's local `2025-12-18T16:00:00`.
    pub date: String,
    /// A run has seen it gone from Telegram.
    pub deleted: bool,
    /// **The text is only in a superseded version**: edited away, so the
    /// message as it reads now does not say it.
    pub in_earlier_version: bool,
    /// The text that matched — the current one, or the earlier version's when
    /// that is the only one that did. **For a screen, never for the log**: it
    /// is other people's conversation, and the log sits beside the executable.
    pub excerpt: String,
}

/// A message's `text` as one plain string.
///
/// Desktop writes `text` as a bare string when the message has no formatting
/// and as an **array** otherwise — plain strings interleaved with entity
/// objects that carry their own `text` (`{"type": "bold", "text": "…"}`). A
/// search over the raw JSON would match key names and miss a word split across
/// two entities, so both shapes are flattened to what a person reads.
pub fn plain_text(text: &Value) -> String {
    match text {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part {
                Value::String(s) => s.as_str(),
                Value::Object(o) => o.get("text").and_then(Value::as_str).unwrap_or(""),
                _ => "",
            })
            .collect(),
        _ => String::new(),
    }
}

/// [`plain_text`] of a stored payload's `text` key.
fn payload_text(payload: &str) -> String {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|v| v.get("text").map(plain_text))
        .unwrap_or_default()
}

/// One topic as the database holds it, as [`Store::topics_of`] reads it.
#[derive(Debug, Clone)]
pub struct StoredTopic {
    pub id: i64,
    pub title: String,
    /// The keys a folder export put after Desktop's three in this topic's
    /// `result.json` header — the topic's own metadata and the chat's details.
    pub head: Map<String, Value>,
}

/// One file a message points at, as [`Store::media_rows_of`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRow {
    pub message_id: i64,
    /// `photo` or `file`.
    pub role: String,
    pub file_id: i64,
    pub kind: String,
    /// Relative to the topic's folder: the name the folder export used, or
    /// would have used.
    pub path: String,
}

/// Merge a freshly read message into one already stored.
///
/// Starts from `stored` and copies [`VOLATILE`] across, removing a key the
/// fresh payload no longer has. Everything else is the stored message,
/// untouched.
///
/// **This is where the database's one real limitation lives.** A key outside
/// the list keeps whatever the build that first saw the message wrote, for
/// good: a later converter fix never reaches an already-stored message, and a
/// new extension key never appears on an old row unless [`ADDED_LATER`] names
/// it. That is the price of not letting a re-read rewrite history, and it is
/// recorded in ROADMAP.
///
/// The result goes back through `order::ordered`, which the json leg proves is
/// a no-op on a real export — so a merged message still emits Desktop's bytes.
pub fn merge_volatile(
    stored: &Map<String, Value>,
    fresh: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = stored.clone();
    for key in VOLATILE {
        if *key == "reactions" && same_reactions(stored.get(*key), fresh.get(*key)) {
            continue;
        }
        match fresh.get(*key) {
            Some(v) => {
                out.insert((*key).to_string(), v.clone());
            }
            None => {
                out.remove(*key);
            }
        }
    }
    // A media key the earlier run declined to fetch. See [`MEDIA_KEYS`]: the
    // placeholder is a record of a refusal, not of what the message carried,
    // and a run that has now fetched the file must be allowed to say so.
    for (key, size) in MEDIA_KEYS {
        let was_skipped = out
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(tgx_format::placeholder::is_skipped);
        if !was_skipped {
            continue;
        }
        match fresh.get(*key) {
            Some(v) => {
                out.insert((*key).to_string(), v.clone());
            }
            None => {
                out.remove(*key);
            }
        }
        if let Some(v) = fresh.get(*size) {
            out.insert((*size).to_string(), v.clone());
        }
    }
    for key in ADDED_LATER {
        if let (false, Some(v)) = (out.contains_key(*key), fresh.get(*key)) {
            out.insert((*key).to_string(), v.clone());
        }
    }
    tgx_format::order::ordered(&out)
}

/// The same reactions, reading each named reactor by id and not by name.
///
/// **A reactor's name is not part of the message.** The converter writes
/// whatever the run's name book holds for that person at that moment, and the
/// book fills as the read goes: someone who has not posted yet by this point of
/// the walk is named from the roster, someone who has is named from their own
/// messages, and for a contact the two can differ. A full re-read starts at
/// the first message and a sync 500 from the end, so the two named the same
/// reactor differently and every such message was versioned — 848 of 16,608 in
/// one chat and 5,308 of 44,406 in another, on a pass where nothing had been
/// edited, each one then marked "edited" in the viewer.
///
/// So the stored names stand, as a sender's `from` already does. Anything else
/// moving — a count, a reaction, who reacted, when — is a real change and
/// takes the fresh list whole.
fn same_reactions(stored: Option<&Value>, fresh: Option<&Value>) -> bool {
    fn without_names(v: &Value) -> Value {
        let mut v = v.clone();
        for reaction in v.as_array_mut().into_iter().flatten() {
            let recent = reaction.get_mut("recent").and_then(Value::as_array_mut);
            for who in recent.into_iter().flatten() {
                if let Some(who) = who.as_object_mut() {
                    who.remove("from");
                }
            }
        }
        v
    }
    match (stored, fresh) {
        (Some(a), Some(b)) => a == b || without_names(a) == without_names(b),
        (None, None) => true,
        _ => false,
    }
}

pub struct Store {
    conn: libsql::Connection,
    /// Held so the connection cannot outlive the handle that made it.
    _db: libsql::Database,
    path: PathBuf,
    /// **A statement prepared and never run, held so the SQLite handle is
    /// closed once.** libsql 0.9.30 closes it twice: its connection wrapper's
    /// `Drop` calls `disconnect()`, which runs `sqlite3_close_v2` when no other
    /// clone of the connection is alive, and then the wrapped connection's own
    /// `Drop` calls `disconnect()` again — still the only clone, so the freed
    /// handle is closed a second time. Usually that second call reads a stale
    /// "closed" marker and returns an error nobody sees; with another thread
    /// allocating in between it reads reused memory. The analyser's corpus
    /// test, which opens stores on five threads at once, died with an access
    /// violation twice in about a dozen runs on 2026-10-12. This is the one
    /// use-after-free found in the path, but it was **not** proven to be that
    /// crash; see TELEGRAMTOOLS.md's log.
    ///
    /// Every prepared statement holds a clone of the connection. With this one
    /// alive, neither of the two disconnects is the last, so neither closes.
    /// It is declared last, so it is dropped last, and its clone is then the
    /// only one: the handle is closed once, and freed when the statement is
    /// finalized right after. Never stepped, so it holds no lock and reads no
    /// table. Remove it only on a libsql that drops a connection once.
    _close_once: libsql::Statement,
}

impl Store {
    /// Open `path`, creating the file and the schema if they are not there.
    pub async fn open(path: &Path) -> Result<Self, Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = libsql::Builder::new_local(path).build().await?;
        let conn = db.connect()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;

        // **Read back what the pragma actually did.** WAL is what we want — it
        // lets a reader open the file while an export is writing it — but it
        // is not available everywhere, and the case that matters here is real:
        // the output folder is free text and people point it at a network
        // share. SQLite refuses WAL on most of those and stays in the old
        // journal mode, which is correct, and which we would otherwise be
        // recording in the log as WAL.
        let mut rows = conn.query("PRAGMA journal_mode = WAL", ()).await?;
        let mode = match rows.next().await? {
            Some(row) => row.get::<String>(0).unwrap_or_default(),
            None => String::new(),
        };
        // Released before the schema is made: a statement stepped once and
        // still alive is "in progress" to SQLite, and `make_schema`'s COMMIT
        // would be refused for it.
        drop(rows);
        if !mode.eq_ignore_ascii_case("wal") {
            log::warn!(
                "{}: journal mode is {mode:?}, not WAL — a reader cannot open this file while \
                 an export is writing to it (a network share does this)",
                path.display()
            );
        }
        conn.execute_batch("PRAGMA synchronous = NORMAL;").await?;

        let store = Self {
            _close_once: conn.prepare("SELECT 1").await?,
            conn,
            _db: db,
            path: path.to_path_buf(),
        };
        store.ensure_schema().await?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open an existing database **for reading only**.
    ///
    /// For everything that looks rather than syncs — [`Self::chats_in`], the
    /// viewer, a search. Not [`Store::open`], which creates the schema in
    /// whatever it is handed and switches it to WAL: a viewer pointed at the
    /// wrong file must leave it exactly as it found it, and one opened while an
    /// export is writing must not be the second writer. SQLite enforces the
    /// read-only flag, so a write slipped in here fails rather than lands.
    ///
    /// A file this build would not open — another schema version, or not one
    /// of ours at all — answers an error, as `open` does.
    pub async fn open_read(path: &Path) -> Result<Self, Error> {
        let db = libsql::Builder::new_local(path)
            .flags(libsql::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .build()
            .await?;
        let conn = db.connect()?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let store = Self {
            _close_once: conn.prepare("SELECT 1").await?,
            conn,
            _db: db,
            path: path.to_path_buf(),
        };
        let found: i64 = match store
            .row("SELECT value FROM meta WHERE key = 'schema_version'", ())
            .await?
        {
            Some(r) => r.get::<String>(0)?.trim().parse().unwrap_or(-1),
            None => -1,
        };
        if found != SCHEMA_VERSION {
            return Err(Error::Schema {
                found,
                wanted: SCHEMA_VERSION,
            });
        }
        Ok(store)
    }

    /// The chats a database at `path` records, **without writing to it**.
    ///
    /// Not [`Store::open`], which creates the schema in whatever it is given and
    /// switches it to WAL: this is asked of every `.sqlite` found in a folder
    /// the user pointed at, and one that is somebody else's file must come out
    /// of the question untouched. A file this build would not open — another
    /// schema version, or not one of ours at all — answers an error.
    pub async fn chats_in(path: &Path) -> Result<Vec<ChatEntry>, Error> {
        let store = Self::open_read(path).await?;
        // `synced` is the last run that *walked to the end*. A cancelled or
        // failed run also writes a `runs` row, and calling that a sync would
        // tell the list a chat is current when its last attempt stopped short.
        let mut rows = store
            .conn
            .query(
                "SELECT c.id, c.title,
                        (SELECT MAX(finished) FROM runs r
                          WHERE r.chat_id = c.id AND r.reached_end = 1)
                   FROM chats c",
                (),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push(ChatEntry {
                id: r.get::<i64>(0)?,
                title: r.get::<String>(1)?,
                synced: r.get::<Option<i64>>(2)?,
            });
        }
        Ok(out)
    }

    /// Every chat the file records, with its Desktop `type` and how many
    /// messages it holds — most first, then by id.
    ///
    /// **Deleted ones are counted.** This is the analyser's question ("which
    /// chat is this file, and how big"), and the analyser keeps a message
    /// Telegram dropped in its figures; see `tga-db`. A `chats` row with no
    /// messages still answers, with zero.
    pub async fn chat_summaries(&self) -> Result<Vec<ChatSummary>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT c.id, c.title, c.type, COUNT(m.id)
                   FROM chats c LEFT JOIN messages m ON m.chat_id = c.id
                  GROUP BY c.id ORDER BY COUNT(m.id) DESC, c.id",
                (),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push(ChatSummary {
                id: r.get::<i64>(0)?,
                title: r.get::<String>(1)?,
                kind: r.get::<String>(2)?,
                messages: r.get::<i64>(3)?,
            });
        }
        Ok(out)
    }

    /// `(id, title)` of every chat, by id, **without counting anything.**
    ///
    /// Separate from [`Self::chat_summaries`] because the analyser asks it on
    /// every keystroke in a path field, and counting messages per chat is an
    /// index scan over the whole table — long enough on a 450,000-message
    /// archive to feel in a text field that only needs to say what the file is.
    pub async fn chat_titles(&self) -> Result<Vec<(i64, String)>, Error> {
        let mut rows = self
            .conn
            .query("SELECT id, title FROM chats ORDER BY id", ())
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push((r.get::<i64>(0)?, r.get::<String>(1)?));
        }
        Ok(out)
    }

    /// Everyone this file has ever seen in `chat_id`, as the `participants.json`
    /// entry each was stored from and whether they are on the current member
    /// list, ordered by peer key.
    ///
    /// **Current is "seen since the newest whole list".** Every read of the
    /// list stamps the people on it with the run's own time, so `last_seen`
    /// says which read somebody was last on. A short read cannot say who left,
    /// so it only adds its people to the last whole list before it. Short is:
    /// its topic head has `members_complete: false`; it stopped at its run's
    /// `member_limit`, which still says complete; or, when a later run has
    /// replaced the head that would say, it holds under nine tenths of the
    /// members Telegram last counted. With no whole list, the newest one is it.
    pub async fn participants_of(&self, chat_id: i64) -> Result<Vec<(Value, bool)>, Error> {
        let mut rows = self
            .conn
            .query(
                "WITH lists AS (
                     SELECT last_seen AS at, SUM(COUNT(*)) OVER (ORDER BY last_seen DESC) AS held
                       FROM participants WHERE chat_id = ?1 GROUP BY last_seen),
                 whole AS (
                     SELECT at FROM lists
                      WHERE NOT EXISTS (SELECT 1 FROM topics t
                                         WHERE t.chat_id = ?1 AND t.last_seen = at
                                           AND json_extract(t.head, '$.members_complete') = 0)
                        AND (held * 10 >= COALESCE(9 *
                                (SELECT json_extract(t.head, '$.members_count') FROM topics t
                                  WHERE t.chat_id = ?1 ORDER BY t.last_seen DESC LIMIT 1), 0)
                             OR EXISTS (SELECT 1 FROM topics t
                                         WHERE t.chat_id = ?1 AND t.last_seen = at
                                           AND json_extract(t.head, '$.members_complete') = 1))
                        AND NOT EXISTS (SELECT 1 FROM runs r
                                         WHERE r.chat_id = ?1 AND r.started = at
                                           AND json_extract(r.settings, '$.member_limit')
                                               BETWEEN 1 AND held))
                 SELECT info, last_seen >= COALESCE((SELECT MAX(at) FROM whole),
                                                    (SELECT MAX(at) FROM lists))
                   FROM participants WHERE chat_id = ?1 ORDER BY peer",
                params![chat_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push((
                serde_json::from_str(&r.get::<String>(0)?)?,
                r.get::<i64>(1)? != 0,
            ));
        }
        Ok(out)
    }

    /// `(messages with an earlier version kept, versions in total)`.
    pub async fn edit_counts(&self, chat_id: i64) -> Result<(i64, i64), Error> {
        let row = self
            .row(
                "SELECT COUNT(DISTINCT id), COUNT(*) FROM versions WHERE chat_id = ?1",
                params![chat_id],
            )
            .await?;
        Ok(match row {
            Some(r) => (r.get::<i64>(0)?, r.get::<i64>(1)?),
            None => (0, 0),
        })
    }

    async fn ensure_schema(&self) -> Result<(), Error> {
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .await?;
        let mut found = self.schema_version().await?;
        if found.is_none() {
            found = self.make_schema().await?;
        }
        // `None` here means the schema was made just now, by this call.
        if let Some(v) = found {
            // A value that is not a number is a file this build cannot
            // account for, which is the same answer as a version it does
            // not know: refuse it. `-1` can never equal SCHEMA_VERSION.
            let found: i64 = v.trim().parse().unwrap_or(-1);
            if found != SCHEMA_VERSION {
                return Err(Error::Schema {
                    found,
                    wanted: SCHEMA_VERSION,
                });
            }
        }
        self.conn.execute_batch(USERPICS).await?;
        Ok(())
    }

    /// Create [`SCHEMA`] and its version row, unless another opener got there
    /// first; answers the version that opener wrote, or `None` if this made it.
    ///
    /// **One transaction, version row included.** The tables used to be
    /// created first and the version row inserted after, so a kill or a full
    /// disk in between left a file with `chats` and no version: every later
    /// open ran SCHEMA again and died on "table chats already exists", and the
    /// user had to find and delete the file. SQLite's DDL is transactional, so
    /// now the file is either ours or still empty.
    ///
    /// IMMEDIATE takes the write lock up front, and the version is read again
    /// under it: the window and the CLI can share an export root, and the
    /// second opener of a fresh file must find the first one's schema rather
    /// than create it twice.
    async fn make_schema(&self) -> Result<Option<String>, Error> {
        self.conn.execute_batch("BEGIN IMMEDIATE;").await?;
        let made = async {
            let found = self.schema_version().await?;
            if found.is_none() {
                self.conn.execute_batch(SCHEMA).await?;
                self.conn
                    .execute(
                        "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
                        params![SCHEMA_VERSION.to_string()],
                    )
                    .await?;
            }
            self.conn.execute_batch("COMMIT;").await?;
            Ok::<_, Error>(found)
        }
        .await;
        if made.is_err() && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK;").await;
        }
        made
    }

    /// The `schema_version` row of `meta`, as stored.
    ///
    /// **Read to the end, not to the first row.** [`Self::make_schema`] asks
    /// this inside its transaction, and a statement stepped once and not run
    /// to completion is still "in progress" to SQLite, which then refuses the
    /// COMMIT.
    async fn schema_version(&self) -> Result<Option<String>, Error> {
        let mut rows = self
            .conn
            .query("SELECT value FROM meta WHERE key = 'schema_version'", ())
            .await?;
        let mut found = None;
        while let Some(r) = rows.next().await? {
            found.get_or_insert_with(|| r.get::<String>(0).unwrap_or_default());
        }
        Ok(found)
    }

    /// Whether this file has the [`USERPICS`] table: one a build before it
    /// wrote and none since has opened for writing does not, and a read-only
    /// open cannot add it.
    async fn has_userpics(&self) -> Result<bool, Error> {
        Ok(self
            .row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'userpics'",
                (),
            )
            .await?
            .is_some())
    }

    /// The first row of a query, or `None` if it returned no rows.
    async fn row(
        &self,
        sql: &str,
        args: impl IntoParams,
    ) -> Result<Option<libsql::Row>, libsql::Error> {
        let mut rows = self.conn.query(sql, args).await?;
        rows.next().await
    }

    // --- chats and topics ---------------------------------------------------

    /// Does this file already hold a chat that is **not** `chat_id`?
    ///
    /// **The one question a per-chat file cannot answer from its name.** Two
    /// chats can sanitise to the same filename — "Support" and "Support?" both
    /// become `Support` — and the exporter names a file after the chat because
    /// a name that changed between runs would turn every sync into a fresh
    /// archive. So the check is against what the file *contains*: a chat that
    /// finds somebody else in the file it was about to open takes a
    /// distinguished name instead, and keeps taking it on every later run
    /// because the answer here does not change.
    ///
    /// Asked of `chats` rather than `messages`, because a chat is recorded on
    /// the way in — before its first message is merged, and even if it turns
    /// out to have none. A collision detected only once messages existed would
    /// let two chats share the empty file that one of them just created.
    pub async fn holds_another_chat(&self, chat_id: i64) -> Result<bool, Error> {
        let row = self
            .row(
                "SELECT 1 FROM chats WHERE id <> ?1 LIMIT 1",
                params![chat_id],
            )
            .await?;
        Ok(row.is_some())
    }

    /// `first_seen` is set once and never moved; `last_seen` is this run.
    pub async fn upsert_chat(
        &self,
        id: i64,
        title: &str,
        kind: &str,
        now: i64,
    ) -> Result<(), Error> {
        self.conn
            .execute(
                "INSERT INTO chats (id, title, type, first_seen, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(id) DO UPDATE SET title = ?2, type = ?3, last_seen = ?4",
                params![id, title, kind, now],
            )
            .await?;
        Ok(())
    }

    pub async fn upsert_topic(
        &self,
        chat_id: i64,
        id: i64,
        title: &str,
        head: &Map<String, Value>,
        now: i64,
    ) -> Result<(), Error> {
        let head = serde_json::to_string(head)?;
        self.conn
            .execute(
                "INSERT INTO topics (chat_id, id, title, head, first_seen, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(chat_id, id) DO UPDATE SET title = ?3, head = ?4, last_seen = ?5",
                params![chat_id, id, title, head, now],
            )
            .await?;
        Ok(())
    }

    /// The chat's title and Desktop `type` string, or `None` for a chat this
    /// file does not record.
    pub async fn chat(&self, chat_id: i64) -> Result<Option<(String, String)>, Error> {
        let row = self
            .row(
                "SELECT title, type FROM chats WHERE id = ?1",
                params![chat_id],
            )
            .await?;
        Ok(match row {
            Some(r) => Some((r.get::<String>(0)?, r.get::<String>(1)?)),
            None => None,
        })
    }

    /// Every topic recorded for a chat, by id.
    ///
    /// **Not every topic a message names.** A message keeps the topic it was
    /// filed under for good, and the row describing that topic is only written
    /// by a run that listed it — so a reader that needs every topic holding
    /// messages asks [`Self::message_topics`] as well.
    pub async fn topics_of(&self, chat_id: i64) -> Result<Vec<StoredTopic>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT id, title, head FROM topics WHERE chat_id = ?1 ORDER BY id",
                params![chat_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(StoredTopic {
                id: row.get::<i64>(0)?,
                title: row.get::<String>(1)?,
                head: serde_json::from_str(&row.get::<String>(2)?)?,
            });
        }
        Ok(out)
    }

    /// The distinct topic ids this chat's messages are filed under, ascending.
    pub async fn message_topics(&self, chat_id: i64) -> Result<Vec<i64>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT DISTINCT topic_id FROM messages WHERE chat_id = ?1 ORDER BY topic_id",
                params![chat_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(row.get::<i64>(0)?);
        }
        Ok(out)
    }

    // --- messages -----------------------------------------------------------

    /// `(everything stored, everything Telegram still has)`.
    ///
    /// The difference is what earlier runs concluded was deleted, which is the
    /// number worth putting in the log: an archive of 6,643 messages of which
    /// 12 no longer exist on Telegram is a different thing from one of 6,631.
    pub async fn message_count(&self, chat_id: i64) -> Result<(i64, i64), Error> {
        let row = self
            .row(
                "SELECT COUNT(*), COUNT(*) FILTER (WHERE deleted_seen IS NULL)
                 FROM messages WHERE chat_id = ?1",
                params![chat_id],
            )
            .await?;
        Ok(match row {
            Some(r) => (r.get::<i64>(0)?, r.get::<i64>(1)?),
            None => (0, 0),
        })
    }

    /// When the newest *finished* update of `chat_id` ran: its `runs.started`,
    /// which is also the `first_seen` of every message it added. `None` when
    /// no update has finished.
    ///
    /// One update is one timestamp — the engine stamps the run, every message
    /// it inserts and the run's end with the same `seen_at` — so "what the
    /// updates after this one added" is a comparison on `first_seen`. A run
    /// still going is left out: the messages it has added so far are not all
    /// it will add.
    pub async fn last_update(&self, chat_id: i64) -> Result<Option<i64>, Error> {
        let row = self
            .row(
                "SELECT MAX(started) FROM runs WHERE chat_id = ?1 AND finished IS NOT NULL",
                params![chat_id],
            )
            .await?;
        Ok(match row {
            Some(r) => r.get::<Option<i64>>(0)?,
            None => None,
        })
    }

    /// What the finished updates after `after` and up to `through` added:
    /// how many of them added anything, and the ids of the messages they
    /// added, oldest id first. `after: None` is every update up to `through`.
    pub async fn added_by_updates(
        &self,
        chat_id: i64,
        after: Option<i64>,
        through: i64,
    ) -> Result<(usize, Vec<i64>), Error> {
        let after = after.unwrap_or(i64::MIN);
        let updates = self
            .row(
                "SELECT COUNT(*) FROM runs
                  WHERE chat_id = ?1 AND finished IS NOT NULL AND new > 0
                    AND started > ?2 AND started <= ?3",
                params![chat_id, after, through],
            )
            .await?
            .map(|r| r.get::<i64>(0))
            .transpose()?
            .unwrap_or(0);
        let mut rows = self
            .conn
            .query(
                "SELECT id FROM messages
                  WHERE chat_id = ?1 AND first_seen > ?2 AND first_seen <= ?3
                  ORDER BY id",
                params![chat_id, after, through],
            )
            .await?;
        let mut ids = Vec::new();
        while let Some(r) = rows.next().await? {
            ids.push(r.get::<i64>(0)?);
        }
        Ok((updates.max(0) as usize, ids))
    }

    /// How many stored messages of `chat_id` were sent at or after `since`
    /// (unix seconds). On the date index, so it is cheap on any size.
    pub async fn count_since(&self, chat_id: i64, since: i64) -> Result<usize, Error> {
        let row = self
            .row(
                "SELECT COUNT(*) FROM messages WHERE chat_id = ?1 AND date_unixtime >= ?2",
                params![chat_id, since],
            )
            .await?;
        Ok(match row {
            Some(r) => r.get::<i64>(0)?.max(0) as usize,
            None => 0,
        })
    }

    /// When the newest stored message of `chat_id` was sent, unix seconds.
    /// `None` when none is stored.
    pub async fn newest(&self, chat_id: i64) -> Result<Option<i64>, Error> {
        let row = self
            .row(
                "SELECT MAX(date_unixtime) FROM messages WHERE chat_id = ?1",
                params![chat_id],
            )
            .await?;
        Ok(match row {
            Some(r) => r.get::<Option<i64>>(0)?,
            None => None,
        })
    }

    /// Has one read of `chat_id` from its first message to its last finished,
    /// downloads included? A run that was stopped or failed has no
    /// `reached_end`, and a windowed one says nothing about what is older.
    pub async fn read_whole(&self, chat_id: i64) -> Result<bool, Error> {
        Ok(self
            .row(
                "SELECT 1 FROM runs
                  WHERE chat_id = ?1 AND mode = 'full' AND reached_end = 1 LIMIT 1",
                params![chat_id],
            )
            .await?
            .is_some())
    }

    /// The id to resume a database-only run from: the `keep`-th newest stored
    /// message, or 0 when fewer than that are stored.
    ///
    /// 0 is not a message id, and the read loop treats `offset_id = 0` as "from
    /// the beginning" — so an archive smaller than the window is walked whole,
    /// which is what it should be.
    pub async fn window_start(&self, chat_id: i64, keep: usize) -> Result<i64, Error> {
        let row = self
            .row(
                "SELECT id FROM messages WHERE chat_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2",
                params![chat_id, keep as i64],
            )
            .await?;
        Ok(match row {
            Some(r) => r.get::<i64>(0)?,
            None => 0,
        })
    }

    pub async fn get(&self, chat_id: i64, id: i64) -> Result<Option<StoredMessage>, Error> {
        let row = self
            .row(
                "SELECT topic_id, payload, version, deleted_seen FROM messages
                 WHERE chat_id = ?1 AND id = ?2",
                params![chat_id, id],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(StoredMessage {
            id,
            topic_id: row.get::<i64>(0)?,
            payload: serde_json::from_str(&row.get::<String>(1)?)?,
            version: row.get::<i64>(2)?,
            deleted_seen: row.get::<Option<i64>>(3)?,
        }))
    }

    /// Insert, or update in place keeping the old payload in `versions`.
    ///
    /// `topic_id` is `None` when the run could not resolve topics — a forum
    /// exported with the topic split turned off reports General for every
    /// message, and letting that overwrite what a split run learned would
    /// flatten the whole archive on one careless export. So an unknown topic
    /// inserts as [`NO_TOPIC`] and never overwrites a stored one.
    ///
    /// **A message Telegram returns is not deleted, whatever an earlier run
    /// concluded**: every present branch clears `deleted_seen`. Deletion is a
    /// thing we infer from an absence, and an inference has to yield to an
    /// observation — the message may have been in a gap a cancelled run never
    /// reached.
    pub async fn merge(
        &self,
        chat_id: i64,
        id: i64,
        topic_id: Option<i64>,
        payload: &Map<String, Value>,
        now: i64,
    ) -> Result<Merge, Error> {
        let text = serde_json::to_string(payload)?;
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        // Desktop writes `date_unixtime` as a *string* — see
        // `tgx_format::date_pair`. Stored as an integer here because the
        // column is what a date range query would use.
        let date: i64 = payload
            .get("date_unixtime")
            .and_then(|v| match v {
                Value::String(s) => s.parse().ok(),
                Value::Number(n) => n.as_i64(),
                _ => None,
            })
            .unwrap_or(0);
        let from = payload.get("from_id").and_then(Value::as_str);

        let existing = self
            .row(
                "SELECT payload, version, topic_id FROM messages WHERE chat_id = ?1 AND id = ?2",
                params![chat_id, id],
            )
            .await?;

        let Some(row) = existing else {
            self.conn
                .execute(
                    "INSERT INTO messages
                       (chat_id, id, topic_id, payload, type, date_unixtime, from_id,
                        version, first_seen, last_seen, deleted_seen)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8, NULL)",
                    params![
                        chat_id,
                        id,
                        topic_id.unwrap_or(NO_TOPIC),
                        text,
                        kind,
                        date,
                        from,
                        now
                    ],
                )
                .await?;
            return Ok(Merge::Inserted);
        };

        let stored_text = row.get::<String>(0)?;
        let version = row.get::<i64>(1)?;
        let stored_topic = row.get::<i64>(2)?;
        let topic = topic_id.unwrap_or(stored_topic);

        if stored_text == text {
            self.conn
                .execute(
                    "UPDATE messages SET last_seen = ?3, deleted_seen = NULL, topic_id = ?4
                     WHERE chat_id = ?1 AND id = ?2",
                    params![chat_id, id, now, topic],
                )
                .await?;
            return Ok(Merge::Unchanged);
        }

        self.conn
            .execute(
                "INSERT OR REPLACE INTO versions (chat_id, id, version, payload, seen)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![chat_id, id, version, stored_text, now],
            )
            .await?;
        self.conn
            .execute(
                "UPDATE messages
                    SET payload = ?3, type = ?4, date_unixtime = ?5, from_id = ?6,
                        topic_id = ?7, version = version + 1, last_seen = ?8, deleted_seen = NULL
                  WHERE chat_id = ?1 AND id = ?2",
                params![chat_id, id, text, kind, date, from, topic, now],
            )
            .await?;
        Ok(Merge::Changed {
            previous_version: version,
        })
    }

    /// Mark every stored message above `above_id` that this run did not see.
    ///
    /// **Only ever called after a walk that ended normally.** A cancelled or
    /// stalled run cannot tell "Telegram no longer has it" from "we never got
    /// that far", and marking on the second would write a deletion date onto
    /// most of a chat.
    pub async fn mark_unseen_deleted(
        &self,
        chat_id: i64,
        above_id: i64,
        seen: &HashSet<i64>,
        now: i64,
    ) -> Result<usize, Error> {
        // Collected first, then updated. The alternative is an `IN (…)` list of
        // every id the run saw, which for this chat is six thousand of them in
        // one statement.
        let mut rows = self
            .conn
            .query(
                "SELECT id FROM messages
                  WHERE chat_id = ?1 AND id > ?2 AND deleted_seen IS NULL",
                params![chat_id, above_id],
            )
            .await?;
        let mut gone = Vec::new();
        while let Some(row) = rows.next().await? {
            let id = row.get::<i64>(0)?;
            if !seen.contains(&id) {
                gone.push(id);
            }
        }
        for id in &gone {
            self.conn
                .execute(
                    "UPDATE messages SET deleted_seen = ?3 WHERE chat_id = ?1 AND id = ?2",
                    params![chat_id, *id, now],
                )
                .await?;
        }
        Ok(gone.len())
    }

    /// Copy everything `src` records about `chat_id` into this file.
    ///
    /// For the one-file-for-everything `telegram.sqlite` of earlier builds,
    /// which no run writes into: each of its chats becomes a file of its own.
    /// **What this file already has wins** (`INSERT OR IGNORE`), so splitting
    /// into a database a sync has since started adds the older history and the
    /// deletions it alone saw, and changes nothing the newer file holds. Only
    /// the blobs the chat's own media rows point at come across.
    ///
    /// Returns how many of the chat's messages, media links and files in `src`
    /// this file still lacks afterwards — 0, or the copy did not do what it
    /// says.
    pub async fn split_from(&self, src: &Path, chat_id: i64) -> Result<i64, Error> {
        let src = src.to_string_lossy().into_owned();
        self.conn
            .execute("ATTACH DATABASE ?1 AS src", params![src])
            .await?;
        let copied = self.copy_chat(chat_id).await;
        if copied.is_err() && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK;").await;
        }
        let lacking = async {
            copied?;
            self.lacking_from_src(chat_id).await
        }
        .await;
        // Detached whatever happened above: a file left attached would be
        // held open by this connection for as long as the store lives.
        self.conn.execute_batch("DETACH DATABASE src;").await?;
        lacking
    }

    async fn copy_chat(&self, chat_id: i64) -> Result<(), Error> {
        self.conn.execute_batch("BEGIN;").await?;
        for sql in [
            "INSERT OR IGNORE INTO main.chats SELECT * FROM src.chats WHERE id = ?1",
            "INSERT OR IGNORE INTO main.topics SELECT * FROM src.topics WHERE chat_id = ?1",
            "INSERT OR IGNORE INTO main.messages SELECT * FROM src.messages WHERE chat_id = ?1",
            "INSERT OR IGNORE INTO main.versions SELECT * FROM src.versions WHERE chat_id = ?1",
            "INSERT OR IGNORE INTO main.media SELECT * FROM src.media WHERE chat_id = ?1",
            OTHER_FILES,
            "INSERT OR IGNORE INTO main.participants
                    SELECT * FROM src.participants WHERE chat_id = ?1",
            // Not the id: this file numbers its own runs. A run already here
            // — the same chat, start and mode — is not copied twice.
            "INSERT INTO main.runs (chat_id, started, finished, mode, root, new, changed,
                                    deleted, blobs_added, reached_end, settings)
                  SELECT chat_id, started, finished, mode, root, new, changed,
                         deleted, blobs_added, reached_end, settings
                    FROM src.runs s WHERE s.chat_id = ?1 AND NOT EXISTS
                         (SELECT 1 FROM main.runs r WHERE r.chat_id = s.chat_id
                             AND r.started = s.started AND r.mode = s.mode)",
            "INSERT OR IGNORE INTO main.blobs SELECT * FROM src.blobs
                  WHERE (file_id, kind) IN (SELECT file_id, kind FROM src.media WHERE chat_id = ?1)",
            "INSERT OR IGNORE INTO main.thumbs SELECT * FROM src.thumbs
                  WHERE (file_id, kind) IN (SELECT file_id, kind FROM src.media WHERE chat_id = ?1)",
        ] {
            self.conn.execute(sql, params![chat_id]).await?;
        }
        self.conn.execute_batch("COMMIT;").await?;
        Ok(())
    }

    /// **Fold another database of the same chat into this one**, as if this
    /// file had been the one syncing all along.
    ///
    /// For a chat with a file per old name: builds before the window looked a
    /// chat's database up by the id inside it opened the current title's, so
    /// every rename between two syncs started a fresh file. `src` is the older
    /// one; this is the one still syncing, and what it says about the present
    /// wins. What `src` alone knows comes across:
    ///
    /// - **Messages only it holds**, with their earlier versions. One this
    ///   file's own full read went past later, and did not see, is marked
    ///   deleted as of that read — the conclusion
    ///   [`Self::mark_unseen_deleted`] would have drawn had it been here.
    /// - **The history of a message both hold.** Version numbers are each
    ///   file's own count, so they are not copied: the two chains are joined,
    ///   `src`'s first, and renumbered. A text on both sides of the seam is
    ///   kept once — and "the same" is a sync's test, [`merge_volatile`], so
    ///   two builds writing one message differently is not an edit. A text `src` last saw is recorded as replaced when this
    ///   file first saw the next one.
    /// - **When each thing was first seen**, the earlier of the two — what a
    ///   catch-up and the Viewer count from.
    /// - Media, files, thumbnails, participants, profile pictures and runs,
    ///   where this file has the same row, keeping this file's.
    ///
    /// Not [`Self::split_from`], whose `INSERT OR IGNORE` on `versions` would
    /// file one file's version 2 under the other's, or drop it.
    pub async fn absorb(&self, src: &Path, chat_id: i64) -> Result<Absorbed, Error> {
        let src = src.to_string_lossy().into_owned();
        self.conn
            .execute("ATTACH DATABASE ?1 AS src", params![src])
            .await?;
        let folded = async {
            self.conn.execute_batch("BEGIN;").await?;
            let folded = self.fold(chat_id).await;
            if folded.is_ok() {
                self.conn.execute_batch("COMMIT;").await?;
            }
            folded
        }
        .await;
        if folded.is_err() && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK;").await;
        }
        let done = async {
            let mut done = folded?;
            done.lacking = self.lacking_from_src(chat_id).await?;
            Ok::<Absorbed, Error>(done)
        }
        .await;
        // Detached whatever happened above, as in `split_from`.
        self.conn.execute_batch("DETACH DATABASE src;").await?;
        done
    }

    async fn fold(&self, chat_id: i64) -> Result<Absorbed, Error> {
        let mut done = Absorbed::default();

        // The messages both hold whose chains differ: `src` has earlier
        // versions, or its text is not where this file's chain begins. The
        // rest only need their first sighting moved, below.
        let mut rows = self
            .conn
            .query(
                "SELECT s.id, s.payload, s.last_seen, m.first_seen
                   FROM src.messages s
                   JOIN main.messages m ON m.chat_id = s.chat_id AND m.id = s.id
                  WHERE s.chat_id = ?1
                    AND (s.version > 1 OR s.payload <> COALESCE(
                          (SELECT v.payload FROM main.versions v
                            WHERE v.chat_id = m.chat_id AND v.id = m.id
                            ORDER BY v.version LIMIT 1),
                          m.payload))",
                params![chat_id],
            )
            .await?;
        let mut differ = Vec::new();
        while let Some(r) = rows.next().await? {
            differ.push((
                r.get::<i64>(0)?,
                r.get::<String>(1)?,
                r.get::<i64>(2)?,
                r.get::<i64>(3)?,
            ));
        }
        drop(rows);
        for (id, src_current, src_last_seen, here_first_seen) in differ {
            let mut older = self.chain("src", chat_id, id).await?;
            older.push((src_current, here_first_seen));
            let mut newer = self.chain("main", chat_id, id).await?;
            let current = self
                .row(
                    "SELECT payload FROM main.messages WHERE chat_id = ?1 AND id = ?2",
                    params![chat_id, id],
                )
                .await?
                .map(|r| r.get::<String>(0))
                .transpose()?
                .unwrap_or_default();
            newer.push((current, 0));
            // **Where the two chains meet**: the longest end of `src`'s that
            // is the start of this file's. Usually one text, the one the
            // newer file found on its first read. All of it when `src` was
            // folded in before — a merge stopped between this commit and the
            // rename that follows — which is what makes a second fold of the
            // same file change nothing.
            //
            // **"The same" is what a sync would call the same**: a newer text
            // that `merge_volatile` would not let change the older one. Two
            // builds write a sender, a service message's actor or a skipped
            // file differently, and a sync never makes a version of that; a
            // byte comparison made one of nearly every message in a chat.
            //
            // **And an edit is one Telegram dates after the older text was
            // read.** An edit date the older file read the message after —
            // or none at all — means no edit came between them, so a text or
            // an edit date that differs anyway is the two builds again: one
            // build wrote no `edited` at all, and 532 messages of one chat
            // read as edited for it. `until` is when the older text was last
            // read, which only `src`'s current text records (`last_seen`);
            // an earlier version knows only when it was replaced, which is
            // no bound at all, so it is held to the plain test.
            let edit_time = |m: &Map<String, Value>| {
                m.get("edited_unixtime").and_then(|v| match v {
                    Value::String(s) => s.parse::<i64>().ok(),
                    v => v.as_i64(),
                })
            };
            let same = |a: &str, b: &str, until: Option<i64>| -> bool {
                if a == b {
                    return true;
                }
                let (Ok(a), Ok(mut b)) = (
                    serde_json::from_str::<Map<String, Value>>(a),
                    serde_json::from_str::<Map<String, Value>>(b),
                ) else {
                    return false;
                };
                let edited_between = match until {
                    Some(until) => {
                        edit_time(&b).is_some_and(|t| t > until && edit_time(&a) != Some(t))
                    }
                    None => true,
                };
                if !edited_between {
                    for key in ["edited", "edited_unixtime", "text", "text_entities"] {
                        match a.get(key) {
                            Some(v) => b.insert(key.to_string(), v.clone()),
                            None => b.remove(key),
                        };
                    }
                }
                // Nor is a key the older build did not write yet.
                for key in ADDED_LATER {
                    if !a.contains_key(*key) {
                        b.remove(*key);
                    }
                }
                merge_volatile(&a, &b) == a
            };
            let last = older.len() - 1;
            let overlap = (0..=older.len().min(newer.len()))
                .rev()
                .find(|&k| {
                    (0..k).all(|i| {
                        let at = older.len() - k + i;
                        let until = (at == last).then_some(src_last_seen);
                        same(&older[at].0, &newer[i].0, until)
                    })
                })
                .unwrap_or(0);
            older.truncate(older.len() - overlap);
            if older.is_empty() {
                continue;
            }
            let joined: Vec<(String, i64)> = older.into_iter().chain(newer).collect();
            self.conn
                .execute(
                    "DELETE FROM main.versions WHERE chat_id = ?1 AND id = ?2",
                    params![chat_id, id],
                )
                .await?;
            // The last is this file's current text, which stays where it is.
            let current_version = joined.len() as i64;
            for (n, (payload, seen)) in joined.into_iter().enumerate() {
                let version = n as i64 + 1;
                if version == current_version {
                    break;
                }
                self.conn
                    .execute(
                        "INSERT INTO main.versions (chat_id, id, version, payload, seen)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![chat_id, id, version, payload, seen],
                    )
                    .await?;
            }
            self.conn
                .execute(
                    "UPDATE main.messages SET version = ?3 WHERE chat_id = ?1 AND id = ?2",
                    params![chat_id, id, current_version],
                )
                .await?;
            done.joined += 1;
        }

        // The earlier first sighting, for every row both hold.
        for (table, key) in [
            ("messages", "s.id = t.id"),
            ("topics", "s.id = t.id"),
            ("participants", "s.peer = t.peer"),
        ] {
            self.conn
                .execute(
                    &format!(
                        "UPDATE main.{table} AS t
                            SET first_seen = (SELECT s.first_seen FROM src.{table} s
                                               WHERE s.chat_id = t.chat_id AND {key})
                          WHERE t.chat_id = ?1 AND EXISTS
                                (SELECT 1 FROM src.{table} s
                                  WHERE s.chat_id = t.chat_id AND {key}
                                    AND s.first_seen < t.first_seen)"
                    ),
                    params![chat_id],
                )
                .await?;
        }
        self.conn
            .execute(
                "UPDATE main.chats AS t
                    SET first_seen = (SELECT s.first_seen FROM src.chats s WHERE s.id = t.id)
                  WHERE t.id = ?1 AND EXISTS
                        (SELECT 1 FROM src.chats s WHERE s.id = t.id AND s.first_seen < t.first_seen)",
                params![chat_id],
            )
            .await?;

        // What only `src` holds. The ids are set aside first: once copied,
        // nothing tells them apart from this file's own.
        self.conn
            .execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS absorbing (id INTEGER PRIMARY KEY);
                 DELETE FROM temp.absorbing;",
            )
            .await?;
        self.conn
            .execute(
                "INSERT INTO temp.absorbing
                 SELECT s.id FROM src.messages s
                  WHERE s.chat_id = ?1 AND NOT EXISTS
                        (SELECT 1 FROM main.messages m WHERE m.chat_id = s.chat_id AND m.id = s.id)",
                params![chat_id],
            )
            .await?;
        for sql in [
            "INSERT OR IGNORE INTO main.versions SELECT * FROM src.versions
              WHERE chat_id = ?1 AND id IN (SELECT id FROM temp.absorbing)",
            "INSERT INTO main.messages SELECT * FROM src.messages
              WHERE chat_id = ?1 AND id IN (SELECT id FROM temp.absorbing)",
        ] {
            self.conn.execute(sql, params![chat_id]).await?;
        }
        done.added = self
            .row("SELECT COUNT(*) FROM temp.absorbing", ())
            .await?
            .map(|r| r.get::<i64>(0))
            .transpose()?
            .unwrap_or(0);
        // A full read is a walk from the first message to the last whose
        // sweep marks whatever it did not see; `started` is the stamp it gave
        // everything it did. A message `src` last saw before one of this
        // file's finished full reads, and that read did not bring in, was gone
        // by then. Before this file's runs gain `src`'s, which come last.
        done.found_deleted = self
            .conn
            .execute(
                "UPDATE main.messages AS m
                    SET deleted_seen = (SELECT MIN(r.started) FROM main.runs r
                                         WHERE r.chat_id = m.chat_id AND r.mode = 'full'
                                           AND r.reached_end = 1 AND r.started > m.last_seen)
                  WHERE m.chat_id = ?1 AND m.deleted_seen IS NULL
                    AND m.id IN (SELECT id FROM temp.absorbing)
                    AND EXISTS (SELECT 1 FROM main.runs r
                                 WHERE r.chat_id = m.chat_id AND r.mode = 'full'
                                   AND r.reached_end = 1 AND r.started > m.last_seen)",
                params![chat_id],
            )
            .await? as i64;
        self.conn
            .execute_batch("DELETE FROM temp.absorbing;")
            .await?;

        for sql in [
            "INSERT OR IGNORE INTO main.chats SELECT * FROM src.chats WHERE id = ?1",
            "INSERT OR IGNORE INTO main.topics SELECT * FROM src.topics WHERE chat_id = ?1",
            "INSERT OR IGNORE INTO main.media SELECT * FROM src.media WHERE chat_id = ?1",
            OTHER_FILES,
            "INSERT OR IGNORE INTO main.participants
                    SELECT * FROM src.participants WHERE chat_id = ?1",
            "INSERT OR IGNORE INTO main.blobs SELECT * FROM src.blobs
                  WHERE (file_id, kind) IN (SELECT file_id, kind FROM src.media WHERE chat_id = ?1)",
            "INSERT OR IGNORE INTO main.thumbs SELECT * FROM src.thumbs
                  WHERE (file_id, kind) IN (SELECT file_id, kind FROM src.media WHERE chat_id = ?1)",
            // As in `copy_chat`: this file numbers its own runs.
            "INSERT INTO main.runs (chat_id, started, finished, mode, root, new, changed,
                                    deleted, blobs_added, reached_end, settings)
                  SELECT chat_id, started, finished, mode, root, new, changed,
                         deleted, blobs_added, reached_end, settings
                    FROM src.runs s WHERE s.chat_id = ?1 AND NOT EXISTS
                         (SELECT 1 FROM main.runs r WHERE r.chat_id = s.chat_id
                             AND r.started = s.started AND r.mode = s.mode)",
        ] {
            self.conn.execute(sql, params![chat_id]).await?;
        }

        // Profile pictures, in a file old enough to have them. Named columns:
        // the table was added beside the schema, not in it.
        let has_userpics = self
            .row(
                "SELECT 1 FROM src.sqlite_master WHERE type = 'table' AND name = 'userpics'",
                (),
            )
            .await?
            .is_some();
        if has_userpics {
            self.conn
                .execute(
                    "INSERT OR IGNORE INTO main.userpics
                            (chat_id, peer, photo_id, date, current, first_seen, last_seen)
                     SELECT chat_id, peer, photo_id, date, current, first_seen, last_seen
                       FROM src.userpics WHERE chat_id = ?1",
                    params![chat_id],
                )
                .await?;
            // One picture worn now per person: the one seen last.
            self.conn
                .execute(
                    "UPDATE main.userpics AS u SET current = 0
                      WHERE u.chat_id = ?1 AND u.current = 1 AND EXISTS
                            (SELECT 1 FROM main.userpics o
                              WHERE o.chat_id = u.chat_id AND o.peer = u.peer
                                AND o.current = 1 AND o.last_seen > u.last_seen)",
                    params![chat_id],
                )
                .await?;
            self.conn
                .execute(
                    "INSERT OR IGNORE INTO main.blobs SELECT * FROM src.blobs
                      WHERE kind = ?2
                        AND file_id IN (SELECT photo_id FROM src.userpics WHERE chat_id = ?1)",
                    params![chat_id, USERPIC_KIND],
                )
                .await?;
        }
        Ok(done)
    }

    /// One message's earlier versions in `schema`, oldest first, with when
    /// each was replaced.
    async fn chain(
        &self,
        schema: &str,
        chat_id: i64,
        id: i64,
    ) -> Result<Vec<(String, i64)>, Error> {
        let mut rows = self
            .conn
            .query(
                &format!(
                    "SELECT payload, seen FROM {schema}.versions
                      WHERE chat_id = ?1 AND id = ?2 ORDER BY version"
                ),
                params![chat_id, id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push((r.get::<String>(0)?, r.get::<i64>(1)?));
        }
        Ok(out)
    }

    /// What of the chat in the attached `src` this file still lacks: its
    /// messages, its media rows, and the stored files those point at.
    async fn lacking_from_src(&self, chat_id: i64) -> Result<i64, Error> {
        let row = self
            .row(
                "SELECT
                   (SELECT COUNT(*) FROM src.messages s WHERE s.chat_id = ?1 AND NOT EXISTS
                      (SELECT 1 FROM main.messages m WHERE m.chat_id = s.chat_id AND m.id = s.id))
                 + (SELECT COUNT(*) FROM src.media s WHERE s.chat_id = ?1 AND NOT EXISTS
                      (SELECT 1 FROM main.media m WHERE m.chat_id = s.chat_id
                          AND m.message_id = s.message_id
                          AND m.file_id = s.file_id AND m.kind = s.kind))
                 + (SELECT COUNT(*) FROM src.blobs b
                     WHERE (b.file_id, b.kind) IN (SELECT file_id, kind FROM src.media WHERE chat_id = ?1)
                       AND NOT EXISTS (SELECT 1 FROM main.blobs m
                                        WHERE m.file_id = b.file_id AND m.kind = b.kind))",
                params![chat_id],
            )
            .await?;
        Ok(match row {
            Some(r) => r.get::<i64>(0)?,
            None => 0,
        })
    }

    /// Mark one message gone from Telegram as of `now`, unless it already is.
    ///
    /// For a message recovered from an old export by `tgx import`: a finished
    /// walk already went past it and did not see it, which is the same
    /// conclusion [`Self::mark_unseen_deleted`] draws, reached a run later.
    pub async fn mark_deleted(&self, chat_id: i64, id: i64, now: i64) -> Result<(), Error> {
        self.conn
            .execute(
                "UPDATE messages SET deleted_seen = ?3
                  WHERE chat_id = ?1 AND id = ?2 AND deleted_seen IS NULL",
                params![chat_id, id, now],
            )
            .await?;
        Ok(())
    }

    /// The ids recovered from old exports rather than read from Telegram.
    ///
    /// **No column says so, by design** — a schema change would lock every
    /// older build out of the file. An import writes a `runs` row with mode
    /// `import` and merges at that row's `started`, so a recovered message is
    /// one whose `first_seen` is an import's start.
    pub async fn recovered(&self, chat_id: i64) -> Result<HashSet<i64>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT id FROM messages
                  WHERE chat_id = ?1 AND first_seen IN
                        (SELECT started FROM runs WHERE chat_id = ?1 AND mode = 'import')",
                params![chat_id],
            )
            .await?;
        let mut out = HashSet::new();
        while let Some(row) = rows.next().await? {
            out.insert(row.get::<i64>(0)?);
        }
        Ok(out)
    }

    /// How many superseded payloads this chat has accumulated.
    ///
    /// One per time a re-read found a message different from the stored one.
    /// The archive leg reads it as an assertion: two merges of an export
    /// nobody edited in between must leave this at zero.
    pub async fn version_count(&self, chat_id: i64) -> Result<i64, Error> {
        let row = self
            .row(
                "SELECT COUNT(*) FROM versions WHERE chat_id = ?1",
                params![chat_id],
            )
            .await?;
        Ok(match row {
            Some(r) => r.get::<i64>(0)?,
            None => 0,
        })
    }

    /// Every message id stored for a chat, and whether a run has seen it
    /// deleted on Telegram — what a comparison against an older export needs,
    /// without parsing a single payload.
    pub async fn message_ids(&self, chat_id: i64) -> Result<Vec<(i64, bool)>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT id, deleted_seen IS NOT NULL FROM messages
                  WHERE chat_id = ?1 ORDER BY id",
                params![chat_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get::<i64>(0)?, row.get::<i64>(1)? != 0));
        }
        Ok(out)
    }

    /// What one run found gone and found changed, as `(id, date)` pairs,
    /// oldest first — for the report a sync writes after its counts.
    ///
    /// `at` is the run's one timestamp: [`Self::mark_unseen_deleted`] writes
    /// it as `deleted_seen`, and a merge that kept an earlier version writes it
    /// as that version's `seen`. So both questions are "what carries `at`",
    /// and nothing has to be remembered during the run to answer them.
    ///
    /// Ids and dates, **never text**: the report goes to the log, which sits
    /// beside the executable, and a message is other people's conversation.
    pub async fn changes_at(
        &self,
        chat_id: i64,
        at: i64,
    ) -> Result<(Vec<(i64, String)>, Vec<(i64, String)>), Error> {
        let mut out = (Vec::new(), Vec::new());
        for (sql, into) in [
            (
                "SELECT id, COALESCE(json_extract(payload, '$.date'), '') FROM messages
                  WHERE chat_id = ?1 AND deleted_seen = ?2 ORDER BY id",
                0,
            ),
            (
                "SELECT DISTINCT m.id, COALESCE(json_extract(m.payload, '$.date'), '')
                   FROM versions v JOIN messages m ON m.chat_id = v.chat_id AND m.id = v.id
                  WHERE v.chat_id = ?1 AND v.seen = ?2 ORDER BY m.id",
                1,
            ),
        ] {
            let mut rows = self.conn.query(sql, params![chat_id, at]).await?;
            while let Some(row) = rows.next().await? {
                let pair = (row.get::<i64>(0)?, row.get::<String>(1)?);
                if into == 0 {
                    out.0.push(pair);
                } else {
                    out.1.push(pair);
                }
            }
        }
        Ok(out)
    }

    /// Every message of one topic, oldest first.
    pub async fn messages_of(
        &self,
        chat_id: i64,
        topic_id: i64,
    ) -> Result<Vec<StoredMessage>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT id, payload, version, deleted_seen FROM messages
                  WHERE chat_id = ?1 AND topic_id = ?2 ORDER BY id",
                params![chat_id, topic_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(StoredMessage {
                id: row.get::<i64>(0)?,
                topic_id,
                payload: serde_json::from_str(&row.get::<String>(1)?)?,
                version: row.get::<i64>(2)?,
                deleted_seen: row.get::<Option<i64>>(3)?,
            });
        }
        Ok(out)
    }

    /// Every message of a chat, every topic, oldest first — what a viewer
    /// lists. Deleted ones included: they are the reason to look.
    pub async fn all_messages(&self, chat_id: i64) -> Result<Vec<StoredMessage>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT id, topic_id, payload, version, deleted_seen FROM messages
                  WHERE chat_id = ?1 ORDER BY date_unixtime, id",
                params![chat_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(StoredMessage {
                id: row.get::<i64>(0)?,
                topic_id: row.get::<i64>(1)?,
                payload: serde_json::from_str(&row.get::<String>(2)?)?,
                version: row.get::<i64>(3)?,
                deleted_seen: row.get::<Option<i64>>(4)?,
            });
        }
        Ok(out)
    }

    /// Every superseded payload of one message, oldest first. Empty for a
    /// message nobody has edited — or whose reactions never moved, which also
    /// makes a version; see [`Self::changes_at`].
    pub async fn versions_of(&self, chat_id: i64, id: i64) -> Result<Vec<StoredVersion>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT version, payload, seen FROM versions
                  WHERE chat_id = ?1 AND id = ?2 ORDER BY version",
                params![chat_id, id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(StoredVersion {
                version: row.get::<i64>(0)?,
                payload: serde_json::from_str(&row.get::<String>(1)?)?,
                seen: row.get::<i64>(2)?,
            });
        }
        Ok(out)
    }

    /// The messages of a chat whose text contains `needle`, **ignoring case,
    /// alphabet and marks** ([`crate::fold`]: `djordje` finds `Ђорђе` and
    /// `Đorđe`), oldest first and at most `limit` of them.
    ///
    /// **Earlier versions and deleted messages are searched too**, because
    /// those are what an archive is for: text edited away is found through the
    /// version that still has it, and a message gone from Telegram is found
    /// like any other. See [`Hit`] for how each is flagged.
    ///
    /// **The case is folded here, in Rust, not by SQLite.** SQLite's `lower()`
    /// and `LIKE` fold ASCII only, and these chats are Serbian: `LIKE '%ђорђе%'`
    /// does not find `Ђорђе`. So the text comes out of the database and is
    /// matched here — a scan of every message, which for a chat of a hundred
    /// thousand is a fraction of a second, and costs no index and no schema
    /// change (an FTS5 table would be both, and would lock older builds out of
    /// the file).
    pub async fn search(
        &self,
        chat_id: i64,
        needle: &str,
        limit: usize,
    ) -> Result<Vec<Hit>, Error> {
        let needle = crate::fold::fold(needle.trim());
        if needle.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // The versions first: a message matched only there is still listed in
        // its place among the rest, so they are collected and then consulted
        // during the one ordered pass below. The earliest matching version
        // wins the excerpt.
        let mut earlier: std::collections::HashMap<i64, String> = Default::default();
        let mut rows = self
            .conn
            .query(
                "SELECT id, payload FROM versions WHERE chat_id = ?1 ORDER BY id, version",
                params![chat_id],
            )
            .await?;
        while let Some(row) = rows.next().await? {
            let id = row.get::<i64>(0)?;
            if earlier.contains_key(&id) {
                continue;
            }
            let text = payload_text(&row.get::<String>(1)?);
            if crate::fold::fold(&text).contains(&needle) {
                earlier.insert(id, text);
            }
        }
        drop(rows);

        let mut rows = self
            .conn
            .query(
                "SELECT id, topic_id, COALESCE(json_extract(payload, '$.date'), ''),
                        deleted_seen IS NOT NULL, payload
                   FROM messages WHERE chat_id = ?1 ORDER BY date_unixtime, id",
                params![chat_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            let id = row.get::<i64>(0)?;
            let text = payload_text(&row.get::<String>(4)?);
            let now = crate::fold::fold(&text).contains(&needle);
            let excerpt = match (now, earlier.remove(&id)) {
                (true, _) => text,
                (false, Some(old)) => old,
                (false, None) => continue,
            };
            out.push(Hit {
                id,
                topic_id: row.get::<i64>(1)?,
                date: row.get::<String>(2)?,
                deleted: row.get::<i64>(3)? != 0,
                in_earlier_version: !now,
                excerpt,
            });
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    // --- media --------------------------------------------------------------
    //
    // **Keyed on `(file_id, kind)`, not on `file_id` alone.** Telegram's photo
    // ids and document ids are two spaces, and this file dedupes across every
    // chat it has ever seen, for good — so a bare id is a global, permanent
    // assumption that the two never collide. `kind` is the `_LAYOUT` folder the
    // file's *shape* put it in, which is already on the job, so the second half
    // of the key costs nothing. `NameBook::by_id` takes the same risk but only
    // within one folder and only for the length of a run.

    pub async fn has_blob(&self, file_id: i64, kind: &str) -> Result<bool, Error> {
        Ok(self
            .row(
                "SELECT 1 FROM blobs WHERE file_id = ?1 AND kind = ?2",
                params![file_id, kind],
            )
            .await?
            .is_some())
    }

    /// Store the bytes once. A second call for the same file is a no-op.
    pub async fn put_blob(
        &self,
        file_id: i64,
        kind: &str,
        mime: &str,
        file_name: Option<&str>,
        bytes: &[u8],
        now: i64,
    ) -> Result<(), Error> {
        let size = bytes.len() as i64;
        if size > MAX_BLOB {
            return Err(Error::TooLarge { file_id, size });
        }
        self.conn
            .execute(
                "INSERT OR IGNORE INTO blobs (file_id, kind, mime, file_name, size, bytes, first_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    file_id,
                    kind,
                    mime,
                    file_name,
                    size,
                    libsql::Value::Blob(bytes.to_vec()),
                    now
                ],
            )
            .await?;
        Ok(())
    }

    /// Telegram's own thumbnail for a file. The *rendered* preview
    /// (`<stem>_thumb<ext>`) is an HTML-only artefact and is not stored.
    pub async fn put_thumb(&self, file_id: i64, kind: &str, bytes: &[u8]) -> Result<(), Error> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO thumbs (file_id, kind, bytes) VALUES (?1, ?2, ?3)",
                params![file_id, kind, libsql::Value::Blob(bytes.to_vec())],
            )
            .await?;
        Ok(())
    }

    /// Point a message at a file, whether or not its bytes are here yet: a
    /// link with no blob behind it reads back with no size. `path` is the name
    /// the folder export used, or would have used, and is informational.
    ///
    /// **The file first seen keeps the role.** An edit that swaps the photo
    /// must not detach the one the payload still describes, so once a linked
    /// file's bytes are stored another file is linked beside it, under a role
    /// of its own (`photo:photos:123`; readers look for `photo` and `file`).
    /// Linking the same file again changes nothing, its path included: a later
    /// run numbers its names afresh, and the payload keeps the first.
    pub async fn link_media(
        &self,
        chat_id: i64,
        message_id: i64,
        role: &str,
        file_id: i64,
        kind: &str,
        path: &str,
    ) -> Result<(), Error> {
        let linked = self
            .row(
                "SELECT m.file_id = ?4 AND m.kind = ?5, EXISTS
                        (SELECT 1 FROM blobs b WHERE b.file_id = m.file_id AND b.kind = m.kind)
                   FROM media m WHERE m.chat_id = ?1 AND m.message_id = ?2 AND m.role = ?3",
                params![chat_id, message_id, role, file_id, kind],
            )
            .await?;
        let mut role = role.to_string();
        if let Some(row) = linked {
            if row.get::<i64>(0)? != 0 {
                return Ok(());
            }
            if row.get::<i64>(1)? != 0 {
                role = format!("{role}:{kind}:{file_id}");
            }
        }
        self.conn
            .execute(
                "INSERT OR REPLACE INTO media (chat_id, message_id, role, file_id, kind, path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![chat_id, message_id, role, file_id, kind, path],
            )
            .await?;
        Ok(())
    }

    /// The files one message points at, with what the database knows of each.
    /// Ordered by role so a message's photo and its thumbnail come out the
    /// same way round every time.
    pub async fn media_of(&self, chat_id: i64, message_id: i64) -> Result<Vec<MediaEntry>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT m.role, m.file_id, m.kind, m.path, b.file_name, b.size
                   FROM media m LEFT JOIN blobs b ON b.file_id = m.file_id AND b.kind = m.kind
                  WHERE m.chat_id = ?1 AND m.message_id = ?2 ORDER BY m.role",
                params![chat_id, message_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(MediaEntry {
                role: row.get::<String>(0)?,
                file_id: row.get::<i64>(1)?,
                kind: row.get::<String>(2)?,
                path: row.get::<String>(3)?,
                file_name: row.get::<Option<String>>(4)?,
                size: row.get::<Option<i64>>(5)?,
            });
        }
        Ok(out)
    }

    /// Every media row of a chat, by message id then role.
    ///
    /// One query for the chat rather than one per message: a reader writing a
    /// folder back out visits every message, and six thousand round trips to
    /// find that most of them carry nothing is the slow way to learn it.
    pub async fn media_rows_of(&self, chat_id: i64) -> Result<Vec<MediaRow>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT message_id, role, file_id, kind, path FROM media
                  WHERE chat_id = ?1 ORDER BY message_id, role",
                params![chat_id],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(MediaRow {
                message_id: row.get::<i64>(0)?,
                role: row.get::<String>(1)?,
                file_id: row.get::<i64>(2)?,
                kind: row.get::<String>(3)?,
                path: row.get::<String>(4)?,
            });
        }
        Ok(out)
    }

    /// Every blob's key, size and name — `(file_id, kind, size, file_name)` —
    /// **without its bytes.**
    ///
    /// What the duplicate report groups on before it reads anything: a file
    /// can only equal one of the same length, so the bytes are fetched, one
    /// blob at a time through [`Store::blob`], only for a size more than one
    /// file shares. Selecting `bytes` here would load every file the database
    /// holds at once.
    pub async fn blob_sizes(&self) -> Result<Vec<(i64, String, u64, Option<String>)>, Error> {
        let mut rows = self
            .conn
            .query(
                "SELECT file_id, kind, size, file_name FROM blobs ORDER BY file_id, kind",
                (),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push((
                r.get::<i64>(0)?,
                r.get::<String>(1)?,
                u64::try_from(r.get::<i64>(2)?).unwrap_or(0),
                r.get::<Option<String>>(3)?,
            ));
        }
        Ok(out)
    }

    /// Telegram's own thumbnail for a file, as [`Self::put_thumb`] stored it.
    pub async fn thumb(&self, file_id: i64, kind: &str) -> Result<Option<Vec<u8>>, Error> {
        let row = self
            .row(
                "SELECT bytes FROM thumbs WHERE file_id = ?1 AND kind = ?2",
                params![file_id, kind],
            )
            .await?;
        Ok(match row {
            Some(r) => Some(r.get::<Vec<u8>>(0)?),
            None => None,
        })
    }

    pub async fn blob(&self, file_id: i64, kind: &str) -> Result<Option<Vec<u8>>, Error> {
        let row = self
            .row(
                "SELECT bytes FROM blobs WHERE file_id = ?1 AND kind = ?2",
                params![file_id, kind],
            )
            .await?;
        Ok(match row {
            Some(r) => Some(r.get::<Vec<u8>>(0)?),
            None => None,
        })
    }

    // --- participants and runs ----------------------------------------------

    /// **Ex-members stay.** `participants.json` is a snapshot of who is in the
    /// chat now; this table is who has ever been seen in it, which is the
    /// question an archive gets asked.
    pub async fn upsert_participant(
        &self,
        chat_id: i64,
        peer: &str,
        info: &Value,
        now: i64,
    ) -> Result<(), Error> {
        let info = serde_json::to_string(info)?;
        self.conn
            .execute(
                "INSERT INTO participants (chat_id, peer, info, first_seen, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(chat_id, peer) DO UPDATE SET info = ?3, last_seen = ?4",
                params![chat_id, peer, info, now],
            )
            .await?;
        Ok(())
    }

    // --- profile pictures ---------------------------------------------------

    /// Record that `peer` has had picture `photo_id`, whose bytes are already
    /// in `blobs`. `current` moves the "wearing it now" mark to this one.
    /// A `date` already known is not forgotten by a call that has none.
    pub async fn record_userpic(
        &self,
        chat_id: i64,
        peer: &str,
        photo_id: i64,
        date: Option<i64>,
        current: bool,
        now: i64,
    ) -> Result<(), Error> {
        if current {
            self.conn
                .execute(
                    "UPDATE userpics SET current = 0
                      WHERE chat_id = ?1 AND peer = ?2 AND photo_id <> ?3",
                    params![chat_id, peer, photo_id],
                )
                .await?;
        }
        self.conn
            .execute(
                "INSERT INTO userpics (chat_id, peer, photo_id, date, current, first_seen, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
                 ON CONFLICT(chat_id, peer, photo_id) DO UPDATE
                    SET date = COALESCE(?4, date), current = MAX(current, ?5), last_seen = ?6",
                params![chat_id, peer, photo_id, date, current as i64, now],
            )
            .await?;
        Ok(())
    }

    /// Every picture this file records for `chat_id`: the ones people wear
    /// now first, then by person and newest first. Empty for a file written
    /// before pictures were kept.
    pub async fn userpics_of(&self, chat_id: i64) -> Result<Vec<Userpic>, Error> {
        if !self.has_userpics().await? {
            return Ok(Vec::new());
        }
        let mut rows = self
            .conn
            .query(
                "SELECT u.peer, u.photo_id, u.date, u.current, b.size
                   FROM userpics u
                   JOIN blobs b ON b.file_id = u.photo_id AND b.kind = ?2
                  WHERE u.chat_id = ?1
                  ORDER BY u.current DESC, u.peer, u.date DESC, u.first_seen DESC",
                params![chat_id, USERPIC_KIND],
            )
            .await?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await? {
            out.push(Userpic {
                peer: r.get::<String>(0)?,
                photo_id: r.get::<i64>(1)?,
                date: r.get::<Option<i64>>(2)?,
                current: r.get::<i64>(3)? != 0,
                size: r.get::<i64>(4)?,
            });
        }
        Ok(out)
    }

    /// Open a write transaction, if one is not open already.
    ///
    /// Six thousand messages is six thousand `INSERT`s, and each one outside a
    /// transaction is its own fsync. The engine commits every couple of hundred
    /// so a crash costs a batch rather than a chat.
    pub async fn begin_batch(&self) -> Result<(), Error> {
        if self.conn.is_autocommit() {
            self.conn.execute_batch("BEGIN;").await?;
        }
        Ok(())
    }

    /// Commit whatever is open. **A no-op when nothing is** — which is what
    /// lets every exit path call it without first asking whether it needs to.
    pub async fn commit_batch(&self) -> Result<(), Error> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("COMMIT;").await?;
        }
        Ok(())
    }

    pub async fn start_run(
        &self,
        chat_id: i64,
        mode: &str,
        root: Option<&Path>,
        settings_json: &str,
        now: i64,
    ) -> Result<i64, Error> {
        let root = root.map(|p| p.to_string_lossy().into_owned());
        self.conn
            .execute(
                "INSERT INTO runs (chat_id, started, mode, root, settings)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![chat_id, now, mode, root, settings_json],
            )
            .await?;
        Ok(self.conn.last_insert_rowid())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn finish_run(
        &self,
        run_id: i64,
        new: usize,
        changed: usize,
        deleted: usize,
        blobs_added: usize,
        reached_end: bool,
        now: i64,
    ) -> Result<(), Error> {
        self.conn
            .execute(
                "UPDATE runs SET finished = ?2, new = ?3, changed = ?4, deleted = ?5,
                                 blobs_added = ?6, reached_end = ?7
                  WHERE id = ?1",
                params![
                    run_id,
                    now,
                    new as i64,
                    changed as i64,
                    deleted as i64,
                    blobs_added as i64,
                    i64::from(reached_end)
                ],
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// One temp file per test, modelled on `tgx_tg::output`'s `tmp`.
    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tgx-archive-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{name}.sqlite"));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        path
    }

    async fn store(name: &str) -> Store {
        Store::open(&tmp(name)).await.expect("opening the store")
    }

    fn msg(id: i64, text: &str) -> Map<String, Value> {
        json!({
            "id": id,
            "type": "message",
            "date": "2025-12-18T16:00:00",
            "date_unixtime": "1766071072",
            "from": "Ivana",
            "from_id": "user31774388",
            "text": text,
            "text_entities": [],
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[tokio::test]
    async fn an_older_file_of_the_same_chat_folds_in_as_if_it_had_always_been_here() {
        // The file from before a rename: a full read at 100, a window at 150
        // that saw #2 edited and #4 deleted.
        let old_path = tmp("absorb-old");
        {
            let s = Store::open(&old_path).await.unwrap();
            s.upsert_chat(7, "Old name", "private_supergroup", 100)
                .await
                .unwrap();
            let run = s.start_run(7, "full", None, "{}", 100).await.unwrap();
            for (id, text) in [
                (1, "a"),
                (2, "b"),
                (3, "gone"),
                (4, "x"),
                (6, "t"),
                (7, "u"),
            ] {
                s.merge(7, id, None, &msg(id, text), 100).await.unwrap();
            }
            s.finish_run(run, 6, 0, 0, 0, true, 100).await.unwrap();
            let run = s.start_run(7, "window", None, "{}", 150).await.unwrap();
            for (id, text) in [(1, "a"), (2, "b2"), (3, "gone"), (6, "t"), (7, "u")] {
                let mut m = msg(id, text);
                if id == 2 {
                    m.insert("edited_unixtime".into(), json!("140"));
                }
                s.merge(7, id, None, &m, 150).await.unwrap();
            }
            s.mark_unseen_deleted(7, 0, &[1, 2, 3, 6, 7].into(), 150)
                .await
                .unwrap();
            s.finish_run(run, 0, 1, 1, 0, true, 150).await.unwrap();
            s.put_blob(30, "photos", "image/jpeg", None, b"px", 150)
                .await
                .unwrap();
            s.link_media(7, 3, "photo", 30, "photos", "photos/p.jpg")
                .await
                .unwrap();
        }
        // The file the new name started: a full read at 200 that no longer
        // finds #3, then a window at 300 that sees #2 edited again.
        let new_path = tmp("absorb-new");
        let s = Store::open(&new_path).await.unwrap();
        s.upsert_chat(7, "New name", "private_supergroup", 200)
            .await
            .unwrap();
        let run = s.start_run(7, "full", None, "{}", 200).await.unwrap();
        for (id, text) in [(1, "a"), (2, "b2"), (5, "new")] {
            let mut m = msg(id, text);
            // A later build names senders differently: not an edit, and a
            // sync would never have made a version of it.
            if id == 1 {
                m.insert("from_id".into(), json!("user31774388x"));
            }
            if id == 2 {
                m.insert("edited_unixtime".into(), json!("140"));
            }
            s.merge(7, id, None, &m, 200).await.unwrap();
        }
        // #6 carries an edit date the old file read the message after, which
        // its build never wrote down: the same message twice. #7 was edited
        // once the old file had stopped: an edit.
        for (id, text, edited) in [(6, "t, written otherwise", "120"), (7, "u2", "180")] {
            let mut m = msg(id, text);
            m.insert("edited".into(), json!("e"));
            m.insert("edited_unixtime".into(), json!(edited));
            s.merge(7, id, None, &m, 200).await.unwrap();
        }
        s.finish_run(run, 5, 0, 0, 0, true, 200).await.unwrap();
        let run = s.start_run(7, "window", None, "{}", 300).await.unwrap();
        let mut b3 = msg(2, "b3");
        b3.insert("edited_unixtime".into(), json!("250"));
        s.merge(7, 2, None, &b3, 300).await.unwrap();
        s.finish_run(run, 0, 1, 0, 0, true, 300).await.unwrap();

        let done = s.absorb(&old_path, 7).await.unwrap();
        assert_eq!(
            done,
            Absorbed {
                added: 2,
                found_deleted: 1,
                joined: 2,
                lacking: 0
            }
        );

        assert_eq!(s.message_count(7).await.unwrap(), (7, 5));
        assert!(s.versions_of(7, 6).await.unwrap().is_empty());
        let seven = s.versions_of(7, 7).await.unwrap();
        assert_eq!(seven.len(), 1);
        assert_eq!(seven[0].payload["text"], "u");
        // #2: what the old file saw, then what the new one did, renumbered.
        let two = s.get(7, 2).await.unwrap().unwrap();
        assert_eq!(two.payload["text"], "b3");
        assert_eq!(two.version, 3);
        let chain: Vec<(i64, String, i64)> = s
            .versions_of(7, 2)
            .await
            .unwrap()
            .into_iter()
            .map(|v| {
                (
                    v.version,
                    v.payload["text"].as_str().unwrap().into(),
                    v.seen,
                )
            })
            .collect();
        assert_eq!(
            chain,
            vec![(1, "b".into(), 150), (2, "b2".into(), 300)],
            "b2 once, though both files held it"
        );
        assert!(s.versions_of(7, 1).await.unwrap().is_empty());
        assert_eq!(s.get(7, 1).await.unwrap().unwrap().version, 1);
        // #3 went between the two files: the new one's full read did not
        // find it. #4 the old one saw go, and keeps its date.
        assert_eq!(s.get(7, 3).await.unwrap().unwrap().deleted_seen, Some(200));
        assert_eq!(s.get(7, 4).await.unwrap().unwrap().deleted_seen, Some(150));
        assert!(s.has_blob(30, "photos").await.unwrap());
        // First seen when the old file first saw it; the title is today's.
        let first = |sql: &'static str| {
            let s = &s;
            async move {
                s.row(sql, ())
                    .await
                    .unwrap()
                    .unwrap()
                    .get::<i64>(0)
                    .unwrap()
            }
        };
        assert_eq!(
            first("SELECT first_seen FROM messages WHERE chat_id = 7 AND id = 1").await,
            100
        );
        assert_eq!(
            first("SELECT first_seen FROM chats WHERE id = 7").await,
            100
        );
        assert_eq!(first("SELECT COUNT(*) FROM runs").await, 4);
        let chats = Store::chats_in(&new_path).await.unwrap();
        assert_eq!(chats[0].title, "New name");
        assert_eq!(chats[0].synced, Some(300));

        // A merge stopped before it renamed the old file, run again.
        let again = s.absorb(&old_path, 7).await.unwrap();
        assert_eq!(again, Absorbed::default());
        assert_eq!(s.versions_of(7, 2).await.unwrap().len(), 2);
        assert_eq!(first("SELECT COUNT(*) FROM runs").await, 4);
    }

    #[tokio::test]
    async fn a_fresh_file_belongs_to_whichever_chat_opens_it() {
        // The question one database per chat rests on. A file that has never
        // been written to must not claim to hold somebody else, or the very
        // first export of every chat would take a suffixed name.
        let s = store("owner").await;
        assert!(!s.holds_another_chat(7).await.unwrap());
        s.upsert_chat(7, "Dev Team", "public_supergroup", 100)
            .await
            .unwrap();
        assert!(!s.holds_another_chat(7).await.unwrap(), "its own chat");
        // And a second chat finds the first, which is what sends it to a file
        // of its own rather than into this one.
        assert!(s.holds_another_chat(8).await.unwrap());
    }

    #[tokio::test]
    async fn the_chats_in_a_file_are_read_without_writing_to_it() {
        let s = store("probe").await;
        s.upsert_chat(7, "Dev Team", "public_supergroup", 100)
            .await
            .unwrap();
        let path = s.path().to_path_buf();
        drop(s);
        assert_eq!(
            Store::chats_in(&path).await.unwrap(),
            vec![ChatEntry {
                id: 7,
                title: "Dev Team".into(),
                synced: None,
            }]
        );

        // A database that is not ours is refused, and left as it was found.
        let foreign = tmp("probe-foreign");
        let db = libsql::Builder::new_local(&foreign).build().await.unwrap();
        db.connect()
            .unwrap()
            .execute_batch("CREATE TABLE notes (body TEXT);")
            .await
            .unwrap();
        drop(db);
        let before = std::fs::read(&foreign).unwrap();
        assert!(Store::chats_in(&foreign).await.is_err());
        assert_eq!(std::fs::read(&foreign).unwrap(), before);
    }

    #[tokio::test]
    async fn a_chat_is_recorded_before_it_has_any_messages() {
        // `holds_another_chat` asks `chats` and not `messages` for exactly
        // this: a chat that produced nothing still owns the file it created,
        // so the next chat with the same sanitised title does not adopt it.
        let s = store("empty-owner").await;
        s.upsert_chat(7, "Support", "private_group", 100)
            .await
            .unwrap();
        assert_eq!(s.message_count(7).await.unwrap(), (0, 0));
        assert!(s.holds_another_chat(8).await.unwrap());
    }

    #[tokio::test]
    async fn what_each_update_added_is_told_apart_by_its_stamp() {
        let s = store("updates").await;
        assert_eq!(s.last_update(1).await.unwrap(), None);
        // The first update adds 10 and 11; the second re-reads 11 and adds 12.
        let first = s.start_run(1, "full", None, "{}", 100).await.unwrap();
        s.merge(1, 10, None, &msg(10, "a"), 100).await.unwrap();
        s.merge(1, 11, None, &msg(11, "b"), 100).await.unwrap();
        s.finish_run(first, 2, 0, 0, 0, true, 100).await.unwrap();
        let second = s.start_run(1, "window", None, "{}", 200).await.unwrap();
        s.merge(1, 11, None, &msg(11, "b, edited"), 200)
            .await
            .unwrap();
        s.merge(1, 12, None, &msg(12, "c"), 200).await.unwrap();
        s.finish_run(second, 1, 1, 0, 0, true, 200).await.unwrap();
        // A third is still running: what it has added so far is not counted.
        s.start_run(1, "window", None, "{}", 300).await.unwrap();
        s.merge(1, 13, None, &msg(13, "d"), 300).await.unwrap();

        assert_eq!(s.last_update(1).await.unwrap(), Some(200));
        assert_eq!(
            s.added_by_updates(1, None, 200).await.unwrap(),
            (2, vec![10, 11, 12])
        );
        // An edit is not news: 11 belongs to the update that first stored it.
        assert_eq!(
            s.added_by_updates(1, Some(100), 200).await.unwrap(),
            (1, vec![12])
        );
        assert_eq!(
            s.added_by_updates(1, Some(200), 200).await.unwrap(),
            (0, vec![])
        );
        assert_eq!(s.count_since(1, 1_766_071_072).await.unwrap(), 4);
        assert_eq!(s.count_since(1, 1_766_071_073).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_new_message_is_inserted_and_an_identical_one_is_unchanged() {
        let s = store("insert").await;
        assert_eq!(
            s.merge(1, 10, Some(1), &msg(10, "hi"), 100).await.unwrap(),
            Merge::Inserted
        );
        assert_eq!(
            s.merge(1, 10, Some(1), &msg(10, "hi"), 200).await.unwrap(),
            Merge::Unchanged
        );
        assert_eq!(s.message_count(1).await.unwrap(), (1, 1));
    }

    #[tokio::test]
    async fn a_changed_message_keeps_its_previous_payload_in_versions() {
        let s = store("versions").await;
        s.merge(1, 10, Some(1), &msg(10, "before"), 100)
            .await
            .unwrap();
        let what = s
            .merge(1, 10, Some(1), &msg(10, "after"), 200)
            .await
            .unwrap();
        assert_eq!(
            what,
            Merge::Changed {
                previous_version: 1
            }
        );

        let now = s.get(1, 10).await.unwrap().expect("still there");
        assert_eq!(now.payload["text"], json!("after"));
        assert_eq!(now.version, 2);

        let row = s
            .row(
                "SELECT payload FROM versions WHERE chat_id = 1 AND id = 10 AND version = 1",
                (),
            )
            .await
            .unwrap()
            .expect("the old payload is kept");
        let old: Map<String, Value> = serde_json::from_str(&row.get::<String>(0).unwrap()).unwrap();
        assert_eq!(old["text"], json!("before"));
    }

    #[tokio::test]
    async fn marking_touches_only_unseen_ids_above_the_start() {
        let s = store("marking").await;
        for id in 1..=10 {
            s.merge(1, id, Some(1), &msg(id, "x"), 100).await.unwrap();
        }
        let seen: HashSet<i64> = [6, 7, 9, 10].into_iter().collect();
        assert_eq!(s.mark_unseen_deleted(1, 5, &seen, 300).await.unwrap(), 1);

        assert!(s.get(1, 8).await.unwrap().unwrap().deleted_seen.is_some());
        for id in 1..=5 {
            assert!(
                s.get(1, id).await.unwrap().unwrap().deleted_seen.is_none(),
                "id {id} is below the start and must not be touched"
            );
        }
        assert_eq!(s.message_count(1).await.unwrap(), (10, 9));
    }

    #[tokio::test]
    async fn a_marked_message_is_unmarked_when_telegram_returns_it_again() {
        let s = store("unmark").await;
        for id in [8, 9] {
            s.merge(1, id, Some(1), &msg(id, "x"), 100).await.unwrap();
        }
        s.mark_unseen_deleted(1, 0, &HashSet::new(), 200)
            .await
            .unwrap();
        assert!(s.get(1, 8).await.unwrap().unwrap().deleted_seen.is_some());

        // Returned again, unchanged: unmarked, and no version written — a
        // deletion that turned out not to be one is not a change to the
        // message.
        assert_eq!(
            s.merge(1, 8, Some(1), &msg(8, "x"), 300).await.unwrap(),
            Merge::Unchanged
        );
        assert!(s.get(1, 8).await.unwrap().unwrap().deleted_seen.is_none());
        assert!(s
            .row("SELECT 1 FROM versions WHERE chat_id = 1 AND id = 8", ())
            .await
            .unwrap()
            .is_none());

        // And the one that really is gone stays gone.
        assert!(s.get(1, 9).await.unwrap().unwrap().deleted_seen.is_some());
    }

    #[tokio::test]
    async fn window_start_is_zero_for_a_small_archive_and_the_501st_newest_otherwise() {
        let s = store("window").await;
        for id in 1..=100 {
            s.merge(1, id, Some(1), &msg(id, "x"), 100).await.unwrap();
        }
        assert_eq!(s.window_start(1, 500).await.unwrap(), 0);
        assert_eq!(s.window_start(1, 10).await.unwrap(), 90);
        // 0 means "only what is new": start at the newest stored id.
        assert_eq!(s.window_start(1, 0).await.unwrap(), 100);
    }

    #[tokio::test]
    async fn only_a_full_read_that_finished_counts_as_the_whole_chat() {
        let s = store("read-whole").await;
        // Stopped: a run row that was never finished.
        s.start_run(1, "full", None, "{}", 1).await.unwrap();
        // The window a build before this rule then read.
        let run = s.start_run(1, "window", None, "{}", 2).await.unwrap();
        s.finish_run(run, 0, 0, 0, 0, true, 2).await.unwrap();
        assert!(!s.read_whole(1).await.unwrap());
        let run = s.start_run(1, "full", None, "{}", 3).await.unwrap();
        s.finish_run(run, 0, 0, 0, 0, true, 3).await.unwrap();
        assert!(s.read_whole(1).await.unwrap());
        assert!(!s.read_whole(2).await.unwrap(), "another chat's");
    }

    #[tokio::test]
    async fn two_chats_do_not_see_each_others_messages() {
        let s = store("two-chats").await;
        s.merge(1, 10, Some(1), &msg(10, "one"), 100).await.unwrap();
        s.merge(2, 10, Some(1), &msg(10, "two"), 100).await.unwrap();
        assert_eq!(s.message_count(1).await.unwrap(), (1, 1));
        assert_eq!(s.get(2, 10).await.unwrap().unwrap().payload["text"], "two");
        // Marking one chat leaves the other alone.
        s.mark_unseen_deleted(1, 0, &HashSet::new(), 200)
            .await
            .unwrap();
        assert!(s.get(2, 10).await.unwrap().unwrap().deleted_seen.is_none());
    }

    #[tokio::test]
    async fn an_unresolved_topic_never_overwrites_one_a_split_run_learned() {
        let s = store("topics").await;
        s.merge(1, 10, Some(4242), &msg(10, "x"), 100)
            .await
            .unwrap();
        // A later run with the topic split turned off reports General for
        // everything. It must not flatten the archive.
        s.merge(1, 10, None, &msg(10, "x"), 200).await.unwrap();
        assert_eq!(s.get(1, 10).await.unwrap().unwrap().topic_id, 4242);
        assert_eq!(s.messages_of(1, 4242).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_re_read_adds_the_contact_an_earlier_build_left_out() {
        let bare = msg(10, "");
        let mut full = bare.clone();
        full.insert("contact_information".into(), json!({"first_name": "Ana"}));
        let full = tgx_format::order::ordered(&full);
        assert_eq!(merge_volatile(&bare, &full), full);
        // One already stored is history, and stays when a read has another.
        let mut other = full.clone();
        other.insert("contact_information".into(), json!({"first_name": "Eva"}));
        assert_eq!(merge_volatile(&full, &other), full);
        assert_eq!(merge_volatile(&full, &bare), full);

        // Two builds wrote the message, one with the key: not an edit.
        let old_path = tmp("added-old");
        let old = Store::open(&old_path).await.unwrap();
        old.merge(1, 10, None, &bare, 1).await.unwrap();
        let s = store("added-new").await;
        s.merge(1, 10, None, &full, 2).await.unwrap();
        assert_eq!(s.absorb(&old_path, 1).await.unwrap().joined, 0);
        assert_eq!(s.get(1, 10).await.unwrap().unwrap().payload, full);
    }

    /// `(role, file_id, bytes are here)` of message 10.
    async fn links(s: &Store) -> Vec<(String, i64, bool)> {
        let of = s.media_of(1, 10).await.unwrap();
        of.into_iter()
            .map(|m| (m.role, m.file_id, m.size.is_some()))
            .collect()
    }

    #[tokio::test]
    async fn an_edit_that_swaps_the_photo_keeps_the_first_one_linked() {
        let s = store("swap").await;
        let link = |file: i64, path: &'static str| {
            let s = &s;
            async move { s.link_media(1, 10, "photo", file, "photos", path).await }
        };
        // No bytes yet: the link says so, and another file may take its place.
        link(70, "photos/a.jpg").await.unwrap();
        assert_eq!(links(&s).await, vec![("photo".into(), 70, false)]);
        link(71, "photos/b.jpg").await.unwrap();
        s.put_blob(71, "photos", "image/jpeg", None, b"b", 1)
            .await
            .unwrap();
        // The same file again, under a later run's name.
        link(71, "photos/c.jpg").await.unwrap();
        assert_eq!(s.media_of(1, 10).await.unwrap()[0].path, "photos/b.jpg");
        // The photo is swapped: both stay, the first under `photo`.
        link(72, "photos/d.jpg").await.unwrap();
        link(72, "photos/d.jpg").await.unwrap();
        assert_eq!(
            links(&s).await,
            vec![
                ("photo".into(), 71, true),
                ("photo:photos:72".into(), 72, false)
            ]
        );
    }

    #[tokio::test]
    async fn two_files_linked_to_one_message_both_come_across() {
        // This file met the message after its photo was swapped.
        let old_path = tmp("swap-old");
        let old = Store::open(&old_path).await.unwrap();
        for (split, name) in [(false, "swap-absorb"), (true, "swap-split")] {
            let s = store(name).await;
            for (store, file) in [(&old, 71), (&s, 72)] {
                store.merge(1, 10, None, &msg(10, "x"), 1).await.unwrap();
                store
                    .put_blob(file, "photos", "image/jpeg", None, b"px", 1)
                    .await
                    .unwrap();
                store
                    .link_media(1, 10, "photo", file, "photos", "photos/p.jpg")
                    .await
                    .unwrap();
            }
            // Twice: a second time changes nothing.
            for _ in 0..2 {
                let lacking = if split {
                    s.split_from(&old_path, 1).await.unwrap()
                } else {
                    s.absorb(&old_path, 1).await.unwrap().lacking
                };
                assert_eq!(lacking, 0);
                assert_eq!(
                    links(&s).await,
                    vec![
                        ("photo".into(), 72, true),
                        ("photo:photos:71".into(), 71, true)
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn a_blob_is_stored_once_per_file_id_and_linked_from_every_message() {
        let s = store("blobs").await;
        assert!(!s.has_blob(77, "photos").await.unwrap());
        s.put_blob(77, "photos", "image/jpeg", None, b"first", 100)
            .await
            .unwrap();
        s.put_blob(77, "photos", "image/jpeg", None, b"second", 200)
            .await
            .unwrap();
        assert!(s.has_blob(77, "photos").await.unwrap());
        assert_eq!(s.blob(77, "photos").await.unwrap().unwrap(), b"first");

        // The same id in another kind is another file, not the same one.
        assert!(!s.has_blob(77, "video_files").await.unwrap());

        s.link_media(1, 10, "photo", 77, "photos", "photos/photo_1.jpg")
            .await
            .unwrap();
        s.link_media(1, 11, "photo", 77, "photos", "photos/photo_1.jpg")
            .await
            .unwrap();
        let row = s
            .row("SELECT COUNT(*) FROM media WHERE file_id = 77", ())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), 2);
    }

    #[tokio::test]
    async fn a_chat_reads_back_its_topics_media_and_thumbnails() {
        let s = store("read-back").await;
        s.upsert_chat(7, "Dev Team", "public_supergroup", 100)
            .await
            .unwrap();
        let head = json!({ "topic_id": 3, "topic_pinned": true });
        s.upsert_topic(7, 3, "Backend", head.as_object().unwrap(), 100)
            .await
            .unwrap();
        // A message filed under a topic no run ever listed.
        s.merge(7, 10, Some(9), &msg(10, "x"), 100).await.unwrap();
        s.merge(7, 11, Some(3), &msg(11, "x"), 100).await.unwrap();
        s.put_thumb(77, "video_files", b"tiny").await.unwrap();
        s.link_media(7, 11, "file", 77, "video_files", "video_files/a.mp4")
            .await
            .unwrap();
        s.link_media(8, 11, "file", 78, "video_files", "video_files/b.mp4")
            .await
            .unwrap();

        assert_eq!(
            s.chat(7).await.unwrap(),
            Some(("Dev Team".into(), "public_supergroup".into()))
        );
        assert_eq!(s.chat(8).await.unwrap(), None);
        let topics = s.topics_of(7).await.unwrap();
        assert_eq!(topics.len(), 1);
        assert_eq!(topics[0].title, "Backend");
        assert_eq!(topics[0].head["topic_pinned"], json!(true));
        assert_eq!(s.message_topics(7).await.unwrap(), vec![3, 9]);
        assert_eq!(
            s.media_rows_of(7).await.unwrap(),
            vec![MediaRow {
                message_id: 11,
                role: "file".into(),
                file_id: 77,
                kind: "video_files".into(),
                path: "video_files/a.mp4".into(),
            }],
            "another chat's row stays out"
        );
        assert_eq!(
            s.thumb(77, "video_files").await.unwrap().as_deref(),
            Some(&b"tiny"[..])
        );
        assert_eq!(s.thumb(77, "photos").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_blob_over_the_ceiling_is_refused_not_truncated() {
        let s = store("too-big").await;
        let huge = vec![0u8; (MAX_BLOB + 1) as usize];
        match s
            .put_blob(5, "video_files", "video/mp4", None, &huge, 100)
            .await
        {
            Err(Error::TooLarge { file_id, size }) => {
                assert_eq!(file_id, 5);
                assert_eq!(size, MAX_BLOB + 1);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
        assert!(!s.has_blob(5, "video_files").await.unwrap());
    }

    #[tokio::test]
    async fn a_schema_version_this_build_does_not_know_is_refused() {
        let path = tmp("schema");
        {
            let s = Store::open(&path).await.unwrap();
            s.conn
                .execute(
                    "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                    (),
                )
                .await
                .unwrap();
        }
        match Store::open(&path).await {
            Err(Error::Schema { found, wanted }) => {
                assert_eq!((found, wanted), (99, SCHEMA_VERSION));
            }
            other => panic!("expected a schema refusal, got {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test]
    async fn a_schema_that_fails_partway_leaves_the_file_openable() {
        // A `runs` table is in the way, so the schema batch fails on its
        // *last* statement, after `chats` and every other table were made.
        // Without the transaction those stayed, with no version row, and the
        // file could never be opened again: "table chats already exists".
        let path = tmp("schema-partway");
        {
            let db = libsql::Builder::new_local(&path).build().await.unwrap();
            db.connect()
                .unwrap()
                .execute_batch("CREATE TABLE runs (x INTEGER);")
                .await
                .unwrap();
        }
        assert!(Store::open(&path).await.is_err(), "runs is in the way");
        {
            let db = libsql::Builder::new_local(&path).build().await.unwrap();
            let conn = db.connect().unwrap();
            let mut rows = conn
                .query(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'chats'",
                    (),
                )
                .await
                .unwrap();
            assert!(
                rows.next().await.unwrap().is_none(),
                "the failed schema left `chats` behind"
            );
            drop(rows);
            conn.execute_batch("DROP TABLE runs;").await.unwrap();
        }
        let s = Store::open(&path)
            .await
            .expect("the file opens once cleared");
        s.upsert_chat(7, "Dev Team", "public_supergroup", 100)
            .await
            .unwrap();
        drop(s);
        // And it is now an ordinary file of ours.
        assert!(Store::open(&path).await.is_ok());
    }

    #[tokio::test]
    async fn a_run_records_what_it_did() {
        let s = store("runs").await;
        let id = s
            .start_run(1, "window", None, "{\"export_db\":true}", 100)
            .await
            .unwrap();
        s.finish_run(id, 12, 3, 1, 4, true, 200).await.unwrap();
        let row = s
            .row(
                "SELECT mode, new, changed, deleted, blobs_added, reached_end, finished
                   FROM runs WHERE id = ?1",
                params![id],
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.get::<String>(0).unwrap(), "window");
        assert_eq!(row.get::<i64>(1).unwrap(), 12);
        assert_eq!(row.get::<i64>(5).unwrap(), 1);
        assert_eq!(row.get::<i64>(6).unwrap(), 200);
    }

    #[tokio::test]
    async fn committing_with_nothing_open_is_harmless() {
        let s = store("batch").await;
        s.commit_batch().await.unwrap();
        s.begin_batch().await.unwrap();
        s.begin_batch().await.unwrap();
        s.merge(1, 1, Some(1), &msg(1, "x"), 100).await.unwrap();
        s.commit_batch().await.unwrap();
        s.commit_batch().await.unwrap();
        assert_eq!(s.message_count(1).await.unwrap(), (1, 1));
    }

    fn with_text(id: i64, text: Value) -> Map<String, Value> {
        let mut m = msg(id, "");
        m.insert("text".into(), text);
        m
    }

    #[tokio::test]
    async fn search_finds_current_text_and_ignores_what_does_not_match() {
        let s = store("search-current").await;
        s.merge(1, 10, Some(1), &msg(10, "Sastanak u petak"), 100)
            .await
            .unwrap();
        s.merge(1, 11, Some(1), &msg(11, "nešto drugo"), 100)
            .await
            .unwrap();
        // Another chat in the same file is not this chat's hit.
        s.merge(2, 12, Some(1), &msg(12, "petak"), 100)
            .await
            .unwrap();
        let hits = s.search(1, "PETAK", 50).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, 10);
        assert_eq!(hits[0].date, "2025-12-18T16:00:00");
        assert!(!hits[0].deleted && !hits[0].in_earlier_version);
        assert_eq!(hits[0].excerpt, "Sastanak u petak");
        assert!(s.search(1, "   ", 50).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_finds_text_that_was_edited_away() {
        let s = store("search-version").await;
        s.merge(1, 10, Some(1), &msg(10, "lozinka je 1234"), 100)
            .await
            .unwrap();
        s.merge(1, 10, Some(1), &msg(10, "[obrisano]"), 200)
            .await
            .unwrap();
        let hits = s.search(1, "lozinka", 50).await.unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].in_earlier_version);
        assert_eq!(hits[0].excerpt, "lozinka je 1234");
        // What the message says now is a hit in the ordinary way.
        let now = s.search(1, "obrisano", 50).await.unwrap();
        assert!(!now[0].in_earlier_version);
    }

    #[tokio::test]
    async fn search_finds_a_deleted_message_and_says_so() {
        let s = store("search-deleted").await;
        s.merge(1, 10, Some(1), &msg(10, "vidimo se"), 100)
            .await
            .unwrap();
        s.mark_deleted(1, 10, 300).await.unwrap();
        let hits = s.search(1, "vidimo", 50).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].deleted);
    }

    #[tokio::test]
    async fn search_folds_cyrillic_case_and_alphabet_which_sqlite_cannot() {
        let s = store("search-cyrillic").await;
        s.merge(1, 10, Some(1), &msg(10, "Ђорђе стиже у 5"), 100)
            .await
            .unwrap();
        // And the alphabet: Latin, with or without marks, finds Cyrillic.
        for needle in ["ђорђе", "ЂОРЂЕ", "Ђорђе", "Đorđe", "djordje", "STIZE"] {
            let hits = s.search(1, needle, 50).await.unwrap();
            assert_eq!(hits.len(), 1, "{needle}");
        }
    }

    #[tokio::test]
    async fn search_reads_text_given_as_entities_as_one_string() {
        let s = store("search-entities").await;
        let text = json!([{"type": "bold", "text": "Важно"}, " sutra u 10", {"type": "link", "text": "https://x.rs"}]);
        s.merge(1, 10, Some(1), &with_text(10, text), 100)
            .await
            .unwrap();
        // Across the boundary between an entity and the plain run after it,
        // which a search of the raw JSON would never match.
        let hits = s.search(1, "важно sutra", 50).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].excerpt, "Важно sutra u 10https://x.rs");
        // And the JSON's own key names are not text.
        assert!(s.search(1, "bold", 50).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn search_stops_at_the_limit_oldest_first() {
        let s = store("search-limit").await;
        for id in 1..=5 {
            s.merge(1, id, Some(1), &msg(id, "isto"), 100)
                .await
                .unwrap();
        }
        let ids: Vec<i64> = s
            .search(1, "isto", 3)
            .await
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn a_read_only_store_reads_and_refuses_to_write() {
        let s = store("read-only").await;
        s.merge(1, 10, Some(1), &msg(10, "v1"), 100).await.unwrap();
        s.merge(1, 10, Some(1), &msg(10, "v2"), 200).await.unwrap();
        s.put_blob(
            77,
            "files",
            "application/pdf",
            Some("plan.pdf"),
            b"%PDF",
            100,
        )
        .await
        .unwrap();
        s.link_media(1, 10, "file", 77, "files", "files/plan.pdf")
            .await
            .unwrap();
        s.link_media(1, 10, "thumbnail", 78, "files", "files/plan_thumb.jpg")
            .await
            .unwrap();
        let path = s.path().to_path_buf();
        drop(s);

        let r = Store::open_read(&path).await.unwrap();
        assert_eq!(r.all_messages(1).await.unwrap().len(), 1);
        let versions = r.versions_of(1, 10).await.unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].payload["text"], json!("v1"));
        assert_eq!(versions[0].seen, 200);
        let media = r.media_of(1, 10).await.unwrap();
        assert_eq!(media.len(), 2);
        assert_eq!(media[0].file_name.as_deref(), Some("plan.pdf"));
        assert_eq!(media[0].size, Some(4));
        assert_eq!(media[1].size, None, "linked, but the bytes never arrived");
        assert!(r.merge(1, 11, Some(1), &msg(11, "x"), 300).await.is_err());
    }

    #[test]
    fn merge_volatile_replaces_text_and_reactions_and_keeps_everything_else() {
        let mut stored = msg(10, "before");
        stored.insert("file".into(), json!("files/a.mp3"));
        stored.insert("reactions".into(), json!([{ "emoji": "👍", "count": 1 }]));

        let mut fresh = msg(10, "after");
        fresh.insert("edited".into(), json!("2025-12-19T10:00:00"));
        // The fresh read has no reactions any more, and a different file — one
        // of those must survive and the other must not.
        fresh.insert("file".into(), json!("files/REPLACED.mp3"));

        let out = merge_volatile(&stored, &fresh);
        assert_eq!(out["text"], json!("after"));
        assert_eq!(out["edited"], json!("2025-12-19T10:00:00"));
        assert!(!out.contains_key("reactions"), "a removed reaction is gone");
        assert_eq!(
            out["file"],
            json!("files/a.mp3"),
            "media keys are never taken from a re-read"
        );
        // And the result is in Desktop's key order, so it still emits exactly.
        let keys: Vec<&String> = out.keys().collect();
        let ordered = tgx_format::order::ordered(&out);
        assert_eq!(keys, ordered.keys().collect::<Vec<&String>>());
    }

    #[test]
    fn a_file_the_earlier_run_declined_to_fetch_is_filled_in_later() {
        // Exported once with a 20 MB limit, so Desktop's placeholder went in.
        let mut stored = msg(10, "look at this");
        stored.insert(
            "file".into(),
            json!("(File exceeds maximum size. Change data exporting settings to download.)"),
        );
        // Re-synced with the limit raised: the run has the real path now.
        let mut fresh = msg(10, "look at this");
        fresh.insert("file".into(), json!("video_files/clip.mp4"));
        fresh.insert("file_size".into(), json!(48_000_000));

        let out = merge_volatile(&stored, &fresh);
        assert_eq!(
            out["file"],
            json!("video_files/clip.mp4"),
            "a placeholder is a record of a refusal, not of what the message carried"
        );
    }

    #[test]
    fn a_filled_in_file_brings_its_size_and_leaves_a_real_ones_alone() {
        // Stored by a planner that wrote no thumbnail size beside a skipped
        // thumbnail, and with a file size that is now different.
        let mut stored = msg(10, "x");
        stored.insert("file".into(), json!(tgx_format::placeholder::TOO_LARGE));
        stored.insert("file_size".into(), json!(1));
        stored.insert(
            "thumbnail".into(),
            json!(tgx_format::placeholder::TOO_LARGE),
        );
        stored.insert("photo".into(), json!("photos/photo_1@s.jpg"));
        stored.insert("photo_file_size".into(), json!(7));
        let mut fresh = msg(10, "x");
        fresh.insert("file".into(), json!("video_files/clip.mp4"));
        fresh.insert("file_size".into(), json!(48_000_000));
        fresh.insert("thumbnail".into(), json!("video_files/clip.mp4_thumb.jpg"));
        fresh.insert("thumbnail_file_size".into(), json!(9_000));
        fresh.insert("photo".into(), json!("photos/photo_1@s (1).jpg"));
        fresh.insert("photo_file_size".into(), json!(8));

        let out = merge_volatile(&stored, &fresh);
        assert_eq!(out["file"], json!("video_files/clip.mp4"));
        assert_eq!(out["file_size"], json!(48_000_000));
        assert_eq!(out["thumbnail"], json!("video_files/clip.mp4_thumb.jpg"));
        assert_eq!(out["thumbnail_file_size"], json!(9_000));
        // A real path is history, and so is the size recorded with it.
        assert_eq!(out["photo"], json!("photos/photo_1@s.jpg"));
        assert_eq!(out["photo_file_size"], json!(7));

        // A fresh payload with no size does not take the stored one away.
        fresh.remove("file_size");
        assert_eq!(merge_volatile(&stored, &fresh)["file_size"], json!(1));
    }

    #[test]
    fn a_real_media_path_is_never_overwritten_by_a_re_read() {
        let mut stored = msg(10, "x");
        stored.insert("file".into(), json!("files/original.mp3"));
        let mut fresh = msg(10, "x");
        fresh.insert("file".into(), json!("files/REPLACED.mp3"));

        assert_eq!(
            merge_volatile(&stored, &fresh)["file"],
            json!("files/original.mp3"),
            "only placeholders are replaceable; history is not"
        );
    }

    #[tokio::test]
    async fn a_new_profile_picture_takes_the_current_mark_and_the_old_one_stays() {
        let path = tmp("userpics");
        {
            let s = Store::open(&path).await.unwrap();
            s.put_blob(500, USERPIC_KIND, "image/jpeg", None, b"old", 1)
                .await
                .unwrap();
            s.record_userpic(7, "user1", 500, None, true, 1)
                .await
                .unwrap();
            // A history pass learns the date; a later current-only sync must
            // not forget it.
            s.record_userpic(7, "user1", 500, Some(1_700_000_000), true, 2)
                .await
                .unwrap();
            s.record_userpic(7, "user1", 500, None, true, 3)
                .await
                .unwrap();
            s.put_blob(501, USERPIC_KIND, "image/jpeg", None, b"newer", 4)
                .await
                .unwrap();
            s.record_userpic(7, "user1", 501, None, true, 4)
                .await
                .unwrap();
            // Recorded, but its bytes never arrived: not listed.
            s.record_userpic(7, "user2", 502, None, true, 4)
                .await
                .unwrap();
        }
        let s = Store::open_read(&path).await.unwrap();
        let pics = s.userpics_of(7).await.unwrap();
        assert_eq!(pics.len(), 2);
        assert_eq!((pics[0].photo_id, pics[0].current), (501, true));
        assert_eq!(
            (pics[1].photo_id, pics[1].current, pics[1].date),
            (500, false, Some(1_700_000_000))
        );
        assert_eq!(pics[0].size, 5);
        assert!(s.userpics_of(8).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_file_from_before_pictures_were_kept_reads_as_having_none() {
        let path = tmp("userpics-old");
        {
            let s = Store::open(&path).await.unwrap();
            s.conn.execute_batch("DROP TABLE userpics;").await.unwrap();
        }
        let s = Store::open_read(&path).await.unwrap();
        assert!(s.userpics_of(7).await.unwrap().is_empty());
        drop(s);
        // And the first write open adds the table to it.
        let s = Store::open(&path).await.unwrap();
        s.record_userpic(7, "user1", 1, None, true, 1)
            .await
            .unwrap();
    }

    #[test]
    fn a_reactor_named_differently_is_not_a_change() {
        let reacted = |name: &str, count: i64, date: &str| {
            json!([{ "type": "emoji", "count": count, "emoji": "👍", "recent": [
                { "from": name, "from_id": "user7", "date": date }
            ]}])
        };
        let mut stored = msg(10, "x");
        stored.insert(
            "reactions".into(),
            reacted("Saved Name", 1, "2025-01-01T10:00:00"),
        );

        // The same reaction by the same person; only the run's name for them
        // differs. The stored message stands, byte for byte.
        let mut renamed = msg(10, "x");
        renamed.insert(
            "reactions".into(),
            reacted("Own Name", 1, "2025-01-01T10:00:00"),
        );
        assert_eq!(merge_volatile(&stored, &renamed), stored);

        // A count moving is real, and takes the fresh list whole.
        let mut more = msg(10, "x");
        more.insert(
            "reactions".into(),
            reacted("Own Name", 2, "2025-01-01T10:00:00"),
        );
        assert_eq!(
            merge_volatile(&stored, &more)["reactions"],
            more["reactions"]
        );

        // So is the reaction being made again at another time.
        let mut later = msg(10, "x");
        later.insert(
            "reactions".into(),
            reacted("Saved Name", 1, "2025-02-02T10:00:00"),
        );
        assert_eq!(
            merge_volatile(&stored, &later)["reactions"],
            later["reactions"]
        );
    }

    /// Many stores opened, read and dropped at once, from many threads.
    ///
    /// libsql 0.9.30 closes every connection's SQLite handle twice on drop
    /// (see [`Store`]'s `_close_once`), and the second `sqlite3_close_v2` runs
    /// on freed memory. This did not reproduce the analyser corpus test's two
    /// access violations on its own — what it holds is that many stores at once
    /// keep working, which is the shape the window will have when an export and
    /// an analysis run side by side.
    #[test]
    fn stores_opened_and_dropped_on_many_threads_do_not_crash() {
        let path = tmp("threads");
        let rt = || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
        };
        rt().block_on(async {
            let s = Store::open(&path).await.unwrap();
            s.upsert_chat(7, "Dev Team", "private_supergroup", 100)
                .await
                .unwrap();
            for id in 1..50 {
                s.merge(7, id, Some(1), &msg(id, "hi"), 100).await.unwrap();
            }
        });
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let rt = rt();
                    for _ in 0..150 {
                        rt.block_on(async {
                            let s = Store::open_read(&path).await.unwrap();
                            assert_eq!(s.messages_of(7, 1).await.unwrap().len(), 49);
                            let _ = s.chat_summaries().await.unwrap();
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("a reader thread panicked");
        }
    }

    #[tokio::test]
    async fn the_current_members_are_the_ones_on_the_newest_whole_list() {
        let s = Store::open(&tmp("current-members")).await.unwrap();
        // One read of the member list: who was on it, and what the run wrote.
        // `count` is how many members Telegram says there are.
        async fn read(
            s: &Store,
            at: i64,
            peers: &[&str],
            (complete, count): (bool, i64),
            limit: i64,
        ) {
            let settings = json!({ "member_limit": limit }).to_string();
            s.start_run(7, "window", None, &settings, at).await.unwrap();
            let head = json!({ "members_complete": complete, "members_count": count });
            s.upsert_topic(7, 1, "General", head.as_object().unwrap(), at)
                .await
                .unwrap();
            for peer in peers {
                s.upsert_participant(7, peer, &json!({ "id": peer }), at)
                    .await
                    .unwrap();
            }
        }
        async fn current(s: &Store) -> Vec<String> {
            let all = s.participants_of(7).await.unwrap();
            all.iter()
                .filter(|(_, current)| *current)
                .map(|(info, _)| info["id"].as_str().unwrap().to_string())
                .collect()
        }
        // Only a short list: it is all there is.
        read(&s, 100, &["a", "b", "c"], (false, 9), 0).await;
        assert_eq!(current(&s).await, ["a", "b", "c"]);
        // A whole one: c left.
        read(&s, 200, &["a", "b"], (true, 2), 0).await;
        assert_eq!(current(&s).await, ["a", "b"]);
        // One that broke off after d says nothing about a and b.
        read(&s, 300, &["d"], (false, 3), 0).await;
        assert_eq!(current(&s).await, ["a", "b", "d"]);
        // One refused outright, which listed nobody and took the last one's
        // record of being short with it.
        read(&s, 400, &[], (false, 3), 0).await;
        assert_eq!(current(&s).await, ["a", "b", "d"]);
        // One that stopped at the member limit calls itself complete.
        read(&s, 500, &["e"], (true, 4), 1).await;
        assert_eq!(current(&s).await, ["a", "b", "d", "e"]);
        // And a whole one again, under its limit.
        read(&s, 600, &["a", "e"], (true, 2), 10).await;
        assert_eq!(current(&s).await, ["a", "e"]);
        assert_eq!(s.participants_of(7).await.unwrap().len(), 5, "all are kept");
    }

    /// What the analyser's `tga-db` asks of a file, through a read-only open.
    #[tokio::test]
    async fn the_analysers_questions_are_answered_read_only() {
        let path = tmp("analyser");
        let s = Store::open(&path).await.unwrap();
        s.upsert_chat(7, "Dev Team", "private_supergroup", 100)
            .await
            .unwrap();
        s.upsert_chat(3, "Empty", "personal_chat", 100)
            .await
            .unwrap();
        for id in [10, 11, 12] {
            s.merge(7, id, Some(1), &msg(id, "hi"), 100).await.unwrap();
        }
        // An edit, and a deletion: both still count as messages.
        s.merge(7, 10, Some(1), &msg(10, "edited"), 200)
            .await
            .unwrap();
        s.merge(7, 10, Some(1), &msg(10, "edited again"), 300)
            .await
            .unwrap();
        s.mark_deleted(7, 12, 300).await.unwrap();
        for peer in ["user2", "user1"] {
            s.upsert_participant(7, peer, &json!({"id": peer, "name": peer}), 100)
                .await
                .unwrap();
        }
        drop(s);

        let r = Store::open_read(&path).await.unwrap();
        let chats = r.chat_summaries().await.unwrap();
        assert_eq!(
            chats.iter().map(|c| (c.id, c.messages)).collect::<Vec<_>>(),
            [(7, 3), (3, 0)],
            "most messages first, deleted ones counted, an empty chat listed"
        );
        assert_eq!(chats[0].kind, "private_supergroup");
        assert_eq!(
            r.chat_titles().await.unwrap(),
            [(3, "Empty".to_string()), (7, "Dev Team".to_string())]
        );
        let people = r.participants_of(7).await.unwrap();
        assert_eq!(people[0].0["id"], "user1", "ordered by peer");
        assert_eq!(people.len(), 2);
        assert_eq!(r.edit_counts(7).await.unwrap(), (1, 2));
        assert_eq!(r.edit_counts(3).await.unwrap(), (0, 0));
    }
}
