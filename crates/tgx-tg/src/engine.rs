//! The export engine: **one pass over each chat, oldest to newest.**
//!
//! `iter_messages(peer).reverse(true)` with a resume loop keyed on `offset_id`,
//! routing each message to its topic's [`Output`] as it arrives.
//!
//! **Do not "improve" this into per-topic thread fetches.** `messages.getReplies`
//! returns *nothing* for the General topic — it is not a real message thread —
//! so that approach silently loses it and multiplies requests by the topic
//! count. Routing rules live in [`tgx_media::topics::topic_id_for`].
//!
//! The resume loop exists so a long `FloodWait` mid-history resumes instead of
//! aborting, and gives up only after [`MAX_STALLED_WAITS`] waits with **no
//! progress** — a wait that moved the cursor forward resets the counter. A
//! Telegram server error that outlasts `client::Patient`, and a connection that
//! dropped, resume the same way, after [`UNAVAILABLE_PAUSE`].

use crate::cancel::Cancel;
use crate::client::ChatInfo;
use crate::config::Settings;
use crate::convert::{self, base_message, base_service, NameBook};
use crate::dialogs::Topic;
use crate::download::{self, PendingDownload};
use crate::enrich::{self, Enrichment};
use crate::error::{classify, EnrichError, ExportError};
use crate::output::Output;
use crate::plan;
use grammers_client::session::types::PeerRef;
// The trait, for `peer_ref` on the session store. `SqliteSession` implements
// it; the method is not inherent.
use grammers_client::session::storages::SqliteSession;
use grammers_client::session::types::PeerId;
use grammers_client::session::Session as _;
use grammers_client::Client;
use grammers_tl_types as tl;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tgx_format::peer::PeerKey;
use tgx_media::names::NameBook as MediaNames;
use tgx_media::topics::{topic_id_for, ReplyHeader, GENERAL_TOPIC_ID};

/// How many rate limits with no progress before the read loop gives up.
pub const MAX_STALLED_WAITS: u32 = 10;

/// How long the read loop waits before asking again after Telegram failed on
/// its side, **once `client::Patient` has already re-sent the page three
/// times**.
///
/// Longer than those retries on purpose: an error that outlasted fourteen
/// seconds of them is an outage rather than a blip. Counted against
/// [`MAX_STALLED_WAITS`] like a rate limit, so an outage that does not end
/// still ends the chat — about seven minutes in, with everything read so far
/// kept.
pub const UNAVAILABLE_PAUSE: std::time::Duration = std::time::Duration::from_secs(30);

/// How long to wait before asking for the same page again, or `None` when
/// asking again is no use. Every reader of a history resumes by this rule,
/// counting its waits against [`MAX_STALLED_WAITS`].
pub(crate) fn resume_after(e: &EnrichError) -> Option<std::time::Duration> {
    match e {
        EnrichError::Transient(d) => Some(*d),
        EnrichError::Unavailable(_) | EnrichError::Offline(_) => Some(UNAVAILABLE_PAUSE),
        _ => None,
    }
}

/// How many bytes of files the database ingest stores between commits.
///
/// Each commit lets SQLite fold the log back into the file, so this is also
/// the most the last commit of a chat has left to copy: four seconds of the
/// 16 MB/s a USB exFAT drive managed on 2026-10-15, where one commit of a
/// whole 3.1 GB ingest took six minutes.
const INGEST_COMMIT_BYTES: i64 = 64 * 1024 * 1024;

/// What one chat's export produced.
///
/// **Per-chat tallies live here, never on the exporter.** One exporter serves
/// the whole queue, so a counter on the exporter reported the sum of every chat
/// before this one — chat 3 of a queue claiming 6 extra requests when it made
/// 2. Here the borrow checker enforces what a comment could only request.
#[derive(Debug, Default, Clone)]
pub struct ExportResult {
    /// The folder this chat was written into — `None` for a database-only run,
    /// which writes no folder at all. Everything that offers to open it has to
    /// cope with there being nothing to open.
    pub root: Option<PathBuf>,
    /// The database this chat was synced into — `None` for a folder export.
    /// Not always `<title>/<title>.sqlite`: a title clash puts the chat id in
    /// the name (see [`open_archive`]), so the path is reported
    /// rather than worked out again by whoever wants the file.
    pub database: Option<PathBuf>,
    pub messages: usize,
    pub topics: usize,
    pub empty_topics: usize,
    /// What Telegram said the chat held **before** the read pass started.
    ///
    /// Kept so the difference from `messages` can be reported rather than
    /// guessed at: without it a short export reads exactly like a complete one,
    /// which is what a crash at message 5,609 of 6,600 looked like — a cheerful
    /// summary and a thousand missing messages.
    pub expected: i64,
    /// Enrichments a rate limit or a Telegram server error cost. **Not** the
    /// same as one being refused: this means the data was there and we did not
    /// get it.
    pub enrich_deferred: usize,
    pub extra_requests: usize,
    /// Type names the JSON encoder could not map.
    pub degraded: Vec<String>,
    pub media_downloaded: usize,
    /// Download **jobs** that did not produce their file.
    pub media_failed: usize,
    /// Lines in `missing_media.txt` — always ≥ `media_failed`, because one
    /// failed job takes every path it had already promised down with it (the
    /// file, Telegram's thumbnail, the inline preview).
    ///
    /// It exists because the warning that points the user at that file was
    /// reporting `media_failed`: the run said "21 files could not be fetched —
    /// see missing_media.txt" over a file that listed 42.
    ///
    /// A database-only run has no folder and so no such file; the same paths
    /// go to `tgx.log`, every one of them.
    pub media_missing: usize,
    /// Contacts `own_names` wrote as their `@handle`, and contacts it could not
    /// because they have no handle — **people in this chat**, not messages and
    /// not the queue so far. See `convert::Aliased`.
    pub aliased: (usize, usize),
    pub bytes_downloaded: i64,
    pub members: usize,
    /// **A short member list says so.** A truncated roster is
    /// indistinguishable from a complete one, which makes it worse than none.
    pub members_complete: bool,
    /// Whether this chat has an invite link in its header.
    ///
    /// A flag, not the link. `export_results.html` says the group has one and
    /// prints `[INVITE LINK]` in its place: the link is a **working credential
    /// to a private group** — anyone holding the page can join — and the index
    /// is the file most likely to be opened, mailed or archived somewhere less
    /// careful than `result.json`. Desktop writes the link there in full and
    /// that is where it stays.
    ///
    /// Carried on the result rather than passed down because the header is
    /// built before the read pass and the index is written after it, on nine
    /// different paths including every error return.
    pub has_invite_link: bool,

    // --- the database, all zero when it is off ------------------------------
    /// Messages this run put into the database for the first time.
    pub db_new: usize,
    /// Stored messages Telegram returned differently — an edit, a reaction, a
    /// counter. The payload each one replaced is kept in `versions`.
    pub db_changed: usize,
    /// Stored messages Telegram no longer returns, marked and kept.
    pub db_deleted: usize,
    /// Files whose bytes went into the database this run.
    pub db_blobs: usize,
    /// What the database holds for this chat now.
    pub db_archived: usize,
    /// **This run read only the newest N messages on purpose.**
    ///
    /// A database-only sync, which has no business being measured against the
    /// chat's total. See [`Self::complete`] — this is the flag that keeps the
    /// two kinds of short run apart.
    pub windowed: bool,
    /// **This folder export took in only a range of dates.** Short on purpose,
    /// like a windowed sync, and judged the same way — see [`Self::complete`].
    pub ranged: bool,
    /// The read loop ended because Telegram ran out of messages, rather than
    /// because it was cancelled, stalled or failed — or, for a ranged run,
    /// because it passed the range's last day.
    pub reached_end: bool,
}

impl ExportResult {
    /// Did the run get everything Telegram said was there?
    ///
    /// **A windowed run is judged by `reached_end`, and nothing else is.** It
    /// is tempting to write this as `reached_end || <the old rule>` — the walk
    /// finished, so surely it is complete — and that would quietly disable the
    /// INCOMPLETE warning for *every* export. `Ok(None)` is the ordinary way
    /// the read loop ends, including on the run that read 5,609 of the 6,600
    /// messages Telegram counted, which is the exact failure that warning was
    /// added for. So the two rules are alternatives, not alternatives-with-an-or.
    pub fn complete(&self) -> bool {
        if self.short_by_design() {
            return self.reached_end;
        }
        self.expected == 0 || self.messages as i64 >= self.expected
    }

    /// Did this run set out to read less than the chat? A windowed sync and a
    /// date-ranged export both do, and neither has the chat's size as its
    /// denominator.
    pub fn short_by_design(&self) -> bool {
        self.windowed || self.ranged
    }
}

/// Progress, reported as the run goes.
#[derive(Debug, Clone)]
pub enum Progress {
    /// How many messages this chat holds, published for **every** chat whose
    /// total the run knows — the one it looked up and the one the list had
    /// counted already alike. A row that never hears this has no denominator,
    /// so its progress bar stays empty for the whole export.
    Total {
        chat_id: i64,
        total: i64,
    },
    Messages {
        chat_id: i64,
        done: usize,
        total: i64,
    },
    /// A rate-limit wait, reported because two minutes of silence is
    /// indistinguishable from a hung export.
    FloodWait {
        seconds: u64,
    },
    Topic {
        title: String,
        messages: usize,
    },
    /// Where a chat has got to **after its read**. The media pass and the
    /// database's writes count no messages, so without this a 66,212-message
    /// chat captioned its half-hour of downloads, and the six minutes of its
    /// last commit, as "66,200 of 66,212 messages · under a minute left".
    Stage(Stage),
    Log(String),
    /// One line of per-item detail: a message routed, a file fetched.
    ///
    /// **Never reaches the window's transcript.** That is a 2,000-line ring
    /// whose whole purpose is that the INCOMPLETE-export warning can still be
    /// scrolled to at the end of a long queue — and one chat of six thousand
    /// messages would push every such line out of it. This goes to `tgx.log`
    /// and to the CLI's stdout, both of which are files someone chose to read.
    ///
    /// Only emitted when [`detail_wanted`] is true, so the formatting cost is
    /// not paid on an ordinary run.
    Detail(String),
}

/// The steps of a chat once its messages are read. See [`Progress::Stage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Downloading. Counted over **the whole chat**, every topic's batch
    /// together, so the figure does not restart at each topic. `expected` is
    /// the sum of Telegram's own sizes, and what arrives can end either side
    /// of it — a thumbnail is not in it.
    Files {
        done: usize,
        total: usize,
        bytes: i64,
        expected: i64,
    },
    /// Copying one batch's downloaded files into the database.
    Storing { done: usize, total: usize },
    /// The chat's last commit. Nothing in it can be counted: how long it takes
    /// is the disk's business.
    Committing,
}

/// Is anyone listening for per-item detail?
///
/// Tied to the log level rather than a setting of our own: `RUST_LOG=debug`
/// already means "tell me everything", the file logger already honours it, and
/// a second switch would let the two disagree about what verbose means.
pub fn detail_wanted() -> bool {
    log::log_enabled!(log::Level::Debug)
}

/// Does this run read a trailing window instead of the whole history?
///
/// **Database mode is the incremental one; that is the whole point of it.** A
/// Classic export re-reads the chat from the beginning every time, because it
/// is producing a complete standalone folder. If Database mode did that too it
/// would cost exactly as much and save nothing.
///
/// **Until one full read has finished, every sync reads everything**
/// (`read_whole`, from [`tgx_archive::Store::read_whole`]). The test was
/// whether anything was stored, and the downloads start only after the whole
/// read: a first sync stopped in between had every message and none of their
/// files, and each later window passed the old ones by for good.
pub fn reads_a_window(database_mode: bool, reread_all: bool, read_whole: bool) -> bool {
    database_mode && !reread_all && read_whole
}

/// Is this file worth fetching in Database mode?
///
/// **The question is whether the archive has the bytes, not whether the message
/// is new.** Gating on `Merge::Inserted` looks right and is not: it means a
/// file is only ever fetched on the run that first saw its message, so anything
/// missed the first time — media switched off, over the size limit, a download
/// that failed — is missed for good, and no later sync goes back for it. The
/// database is supposed to end up holding the files.
///
/// `already_stored` cannot answer it alone: nothing reaches `blobs` until the
/// pool has run, so two messages in one run carrying the same file would both
/// pass and the file would be downloaded twice. `already_queued` is what this
/// run has already promised.
fn worth_fetching(file_id: i64, already_queued: bool, already_stored: bool) -> bool {
    file_id != 0 && !already_queued && !already_stored
}

/// Link one message to each of its files, and answer the jobs still to run.
///
/// **The link does not wait for the bytes, and does not depend on a job.** A
/// file sent again gets no job of its own, and a link made after the download
/// therefore reached only the first message to carry it. A link whose bytes
/// never arrive has no blob behind it, which every reader shows as "not saved".
async fn link_and_filter(
    store: &tgx_archive::Store,
    chat_id: i64,
    fresh: Vec<PendingDownload>,
    queued: &mut HashSet<(i64, &'static str)>,
) -> Result<Vec<PendingDownload>, tgx_archive::Error> {
    let mut wanted = Vec::new();
    for pending in fresh {
        let job = &pending.job;
        // A stripped thumbnail: no file of Telegram's, and never archived.
        if job.file_id == 0 {
            continue;
        }
        store
            .link_media(
                chat_id,
                job.message_id,
                job.role,
                job.file_id,
                job.kind,
                &job.dest,
            )
            .await?;
        let key = (job.file_id, job.kind);
        let stored = store.has_blob(job.file_id, job.kind).await?;
        if worth_fetching(job.file_id, queued.contains(&key), stored) {
            queued.insert(key);
            wanted.push(pending);
        }
    }
    Ok(wanted)
}

/// A setting, spelled the way a log reader wants to read it.
/// A date setting for the log: the day as typed, or what an empty one means.
fn day_or<'a>(day: &'a str, open: &'a str) -> &'a str {
    match day.trim() {
        "" => open,
        d => d,
    }
}

fn on_off(v: bool) -> &'static str {
    if v {
        "on"
    } else {
        "off"
    }
}

/// A topic's own metadata, for the head of its `result.json`.
///
/// Everything here arrived with the topic listing, so writing it costs
/// nothing; only `topic_id` was being kept.
fn topic_head(t: &Topic) -> Map<String, Value> {
    let mut head = Map::new();
    head.insert("topic_id".into(), json!(t.id));
    if !t.created_by.is_empty() {
        head.insert("topic_created_by".into(), json!(t.created_by));
    }
    // General is synthesised, not listed, so it has no date: 0, not the epoch.
    if t.created_date != 0 {
        if let Some((date, _)) = tgx_format::date_pair(t.created_date) {
            head.insert("topic_created".into(), json!(date));
        }
    }
    // A string, as Desktop's own extension fields carry ids: a 64-bit
    // document id does not survive a JSON reader that parses numbers as
    // doubles, and this one is only ever compared, never arithmetic.
    if let Some(e) = t.icon_emoji_id {
        head.insert("topic_icon_emoji_id".into(), json!(e.to_string()));
    }
    if t.icon_color != 0 {
        head.insert("topic_icon_color".into(), json!(t.icon_color));
    }
    for (flag, key) in [
        (t.closed, "topic_closed"),
        (t.hidden, "topic_hidden"),
        (t.pinned, "topic_pinned"),
    ] {
        if flag {
            head.insert(key.into(), json!(true));
        }
    }
    head
}

/// One message, as a single line of log.
///
/// Reads the finished payload rather than the TL object, so what it reports is
/// what was actually written — a line saying "photo" for a message whose photo
/// was dropped somewhere between the two would be worse than no line at all.
fn describe(
    m: &Map<String, Value>,
    topic: &str,
    queued: usize,
    archived: Option<tgx_archive::Merge>,
) -> String {
    let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("");
    let id = m.get("id").and_then(Value::as_i64).unwrap_or(0);

    let mut what: Vec<String> = Vec::new();
    if let Some(a) = m.get("action").and_then(Value::as_str) {
        what.push(format!("action={a}"));
    }
    if let Some(t) = m.get("media_type").and_then(Value::as_str) {
        what.push(t.to_string());
    }
    for key in ["photo", "file", "thumbnail", "stripped_thumbnail"] {
        let v = s(key);
        if v.is_empty() {
            continue;
        }
        // The skip placeholder is the interesting case, so name it as one
        // rather than printing the whole parenthesised sentence.
        what.push(if tgx_format::placeholder::is_skipped(v) {
            format!("{key}=skipped")
        } else {
            format!("{key}={v}")
        });
    }
    if m.contains_key("poll") {
        what.push("poll".into());
    }
    if m.contains_key("location_information") {
        what.push("location".into());
    }
    if let Some(r) = m.get("reactions").and_then(Value::as_array) {
        what.push(format!("reactions={}", r.len()));
    }
    if let Some(r) = m.get("reply_to_message_id").and_then(Value::as_i64) {
        what.push(format!("reply_to={r}"));
    }
    if !s("forwarded_from").is_empty() {
        what.push(format!("fwd={}", s("forwarded_from")));
    }
    if queued > 0 {
        what.push(format!("+{queued} download(s)"));
    }
    // The text itself is never logged: `tgx.log` sits beside the executable
    // and an export is other people's conversation. Its length is enough to
    // tell an empty message from a lost one.
    let len = match m.get("text") {
        Some(Value::String(t)) => t.chars().count(),
        Some(Value::Array(a)) => a.len(),
        _ => 0,
    };
    let who = if s("from").is_empty() {
        s("actor")
    } else {
        s("from")
    };
    // What the database made of it, first, because on a re-read that is the
    // only thing that differs between one line and the next — and reading a
    // sync's log means looking for the handful that were not `same`.
    let verdict = match archived {
        Some(tgx_archive::Merge::Inserted) => "new ",
        Some(tgx_archive::Merge::Changed { .. }) => "changed ",
        Some(tgx_archive::Merge::Unchanged) => "same ",
        None => "",
    };
    format!(
        "  #{id} {verdict}[{topic}] {} {who} text:{len}{}{}",
        s("type"),
        if what.is_empty() { "" } else { " " },
        what.join(" ")
    )
}

/// Bytes, at the scale a human reads them.
pub(crate) fn human_bytes(n: i64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / MB)
    } else if n >= 1024 {
        format!("{:.1} kB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// The progress sink.
///
/// `Send` because the whole export runs on a tokio worker thread while the
/// interface lives on GPUI's main thread; without it the future is not `Send`
/// and cannot be submitted at all.
pub type ProgressFn<'a> = &'a mut (dyn FnMut(Progress) + Send);

/// What the two per-message requests recovered, if either fired.
///
/// Carried alongside the message rather than grafted onto it: `grammers`'
/// `Message` is not ours to mutate, and an in-place edit of
/// `reactions.recent_reactions` is exactly the kind that makes it hard to tell
/// afterwards what came off the wire and what we asked for separately.
#[derive(Debug, Default)]
struct MessageExtras {
    /// Everyone who reacted, when the message's own sample was short.
    reactors: Option<Vec<tl::enums::MessagePeerReaction>>,
    /// Real tallies, when the poll came back `min` or all-zero.
    poll_results: Option<tl::enums::PollResults>,
}

/// The forward origin of a message that nothing has named, if there is one.
///
/// Split out of [`ChatExporter::learn_forward_origin`] so the decision is
/// testable: everything around it needs a `Client` and a session store, and this
/// is the part that decides whether a request is made at all.
fn unnamed_forward_origin<'m>(
    m: &'m tl::types::Message,
    names: &NameBook,
) -> Option<&'m tl::enums::Peer> {
    let Some(tl::enums::MessageFwdHeader::Header(fwd)) = &m.fwd_from else {
        return None;
    };
    let peer = fwd.from_id.as_ref()?;
    // Telegram sends `from_name` when the source is a peer we may not know, and
    // `convert.rs` already prefers it over an empty lookup. Nothing to recover
    // when it is there.
    if fwd.from_name.as_deref().is_some_and(|n| !n.is_empty()) {
        return None;
    }
    if !names
        .get(&crate::convert::peer_key(peer).to_string())
        .is_empty()
    {
        return None;
    }
    Some(peer)
}

/// A `tl::enums::Peer` as the session store keys it.
///
/// Deliberately the checked constructors: `PeerId::user`/`chat`/`channel` return
/// `None` for an id outside Telegram's valid range, and the `_unchecked` twins
/// `debug_assert!` — which is a panic in a debug build, on a value that arrives
/// off the wire. An out-of-range id simply goes unresolved, which is the same
/// outcome as a peer the store never cached.
fn session_peer_id(peer: &tl::enums::Peer) -> Option<PeerId> {
    match peer {
        tl::enums::Peer::User(p) => PeerId::user(p.user_id),
        tl::enums::Peer::Chat(p) => PeerId::chat(p.chat_id),
        tl::enums::Peer::Channel(p) => PeerId::channel(p.channel_id),
    }
}

/// What the archive needs to know about a download once it has landed.
///
/// Taken off the job before the pool consumes it. A `DownloadJob` carries the
/// stripped thumbnail's bytes, so cloning the jobs to keep them around would
/// copy those for nothing.
struct Ingest {
    dest: String,
    thumb_dest: Option<String>,
    file_id: i64,
    kind: &'static str,
    mime_type: String,
    /// Bytes that came inside the message rather than off the wire. Never
    /// archived — see `plan.rs`.
    inline: bool,
    /// The name to record beside the bytes.
    ///
    /// The basename of `dest`, which for a document *is* the name Telegram
    /// sent, and for a photo is the `photo_N@stamp.jpg` Desktop synthesises.
    /// Taken from the path rather than carried separately so it cannot come to
    /// disagree with the file it names.
    file_name: Option<String>,
}

impl Ingest {
    fn of(pending: &PendingDownload) -> Self {
        let job = &pending.job;
        Self {
            dest: job.dest.clone(),
            thumb_dest: job.thumb_dest.clone(),
            file_id: job.file_id,
            kind: job.kind,
            mime_type: job.mime_type.clone(),
            inline: job.inline_bytes.is_some(),
            file_name: job
                .dest
                .rsplit('/')
                .next()
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty()),
        }
    }
}

/// One output folder plus the media names it has handed out.
struct TopicSink {
    /// `None` in a database-only run, which writes no `result.json` and no
    /// pages. Everything else about the sink still happens: the payload is
    /// built through this topic's own [`MediaNames`], so the metadata keys and
    /// the file names are identical to what a folder export would have
    /// written.
    output: Option<Output>,
    /// Where this topic's media lands.
    ///
    /// **A field rather than `output.root`**, because in a database-only run
    /// there is no `Output` to ask, and because the two are genuinely different
    /// directories then: the pool downloads into a scratch folder that is
    /// deleted once the bytes are in the database. It is **per topic** either
    /// way — `MediaNames` is per folder, so two topics both hand out
    /// `photos/photo_1.jpg`, and one scratch directory for the whole chat would
    /// have the second topic's download overwrite the first's and put the wrong
    /// bytes in the archive.
    dir: PathBuf,
    /// One [`MediaNames`] per folder — that is what gives each topic its own
    /// `photo_1`, `photo_2`, matching a standalone Desktop export.
    media: MediaNames,
    title: String,
    /// Jobs this folder is waiting on. Filenames are already written into the
    /// JSON and HTML; only the bytes are outstanding.
    jobs: Vec<PendingDownload>,
    /// Messages routed here, counted by the run rather than by a file.
    ///
    /// `Output::count` is the number a folder run reports, and it does not
    /// exist when nothing is being written — so a database-only run would
    /// otherwise report every topic as empty and prune them all.
    stored: usize,
}

pub struct ChatExporter<'a> {
    client: &'a Client,
    settings: &'a Settings,
    /// The only state that may sit on the exporter is what is genuinely global
    /// to Telegram — ids that mean the same thing in every chat.
    names: NameBook,
    /// The session store, for peers grammers cached but will not hand over.
    ///
    /// `Message::peers` is `pub(crate)`, so the only peers reachable from a
    /// message are its sender and its chat — but the session has been caching
    /// *every* peer every response carried since the account signed in, forward
    /// origins included. It holds no names, only ids and access hashes, which is
    /// exactly the half a `PeerRef` is missing. See
    /// [`Self::learn_forward_origin`].
    session: Arc<SqliteSession>,
    /// Peers already looked up through the session store, successfully or not.
    ///
    /// One request per *person*, not per message: the 94 empty forward names in
    /// the last live run belonged to 13 people. Shared by the forward-origin and
    /// service-message paths, which ask the same question about the same store.
    peers_tried: std::collections::HashSet<String>,
    /// **The chat being exported right now, and its own database.**
    ///
    /// One file per chat — see [`open_archive`]. It was one store for the
    /// whole queue, opened once in `new`, which meant a queue of six chats put
    /// six people's conversations into a single file in the folder most likely
    /// to be copied to a drive.
    ///
    /// Still a field rather than a parameter threaded through the run, because
    /// forty call sites below ask `self.store` the same question and a
    /// forty-first argument helps none of them. Replaced at the top of every
    /// [`run`](Self::run); assigning drops the previous connection, which is
    /// what closes the last chat's file.
    ///
    /// Opened here rather than by the callers, so neither `tgx-app` nor the CLI
    /// has to name `tgx-archive` — the window may depend only on `tgx-ui` and
    /// `tgx-tg`, and `layering.rs` fails the build if that changes.
    store: Option<tgx_archive::Store>,
    /// **A database the caller already found**, to sync into instead of the
    /// one the title names. See [`Self::sync_into`].
    archive_at: Option<PathBuf>,
    /// Everyone this chat's run met whose profile picture can be asked for:
    /// the roster and every sender. **This chat's**, cleared at the top of
    /// every run — a picture belongs in the database of a chat its owner is
    /// in, not in every chat after it in the queue.
    faces: crate::userpics::Faces,
    /// How many of this chat's messages carried media no key exists for, by
    /// kind. Cleared with `faces`.
    unconverted: std::collections::BTreeMap<&'static str, usize>,
}

impl<'a> ChatExporter<'a> {
    pub fn new(client: &'a Client, settings: &'a Settings, session: Arc<SqliteSession>) -> Self {
        Self {
            client,
            settings,
            names: NameBook {
                own_names: settings.own_names,
                ..NameBook::default()
            },
            session,
            peers_tried: std::collections::HashSet::new(),
            store: None,
            archive_at: None,
            faces: Default::default(),
            unconverted: Default::default(),
        }
    }

    /// Sync the next run into this file rather than the one the chat's title
    /// names. The next run only: it is cleared as that run starts.
    ///
    /// For a caller that found the database by what is **inside** it —
    /// [`archived_chats`] — and so already knows which file is this chat's.
    /// Worked out again from the title, a chat renamed on Telegram since the
    /// last run, or a file whose name was never quite the title, would get a
    /// fresh database beside the old one, and the old one would stop moving
    /// without anything saying so.
    pub fn sync_into(&mut self, path: PathBuf) {
        self.archive_at = Some(path);
    }

    /// Export one chat into `root`.
    ///
    /// `chat` is a **parameter**, not a field: with `chat_concurrency` above 1
    /// the second run to start would overwrite a field, and the first would go
    /// on asking Telegram about the wrong conversation and writing the answers
    /// into its own export as fact.
    ///
    /// **`cancel` is honoured, not obeyed instantly.** Every exit, cancelled or
    /// failed or finished, comes back through here to [`Self::close_all`]
    /// before it returns, because the JSON is streamed: an output dropped at
    /// the point of the click leaves a *zero-byte* file, which is worse than
    /// the partial export the user asked to keep.
    ///
    /// **One exit, not nine.** `close_all` was called by hand at every return
    /// of the body, nine copies of the same nine arguments, and every `?`
    /// between them skipped it: a `SQLITE_BUSY` on one `put_blob` rolled back
    /// every message merged since the last commit and the whole media ingest,
    /// and closed no topic. The body now only returns, and this drains whatever
    /// it returned.
    pub async fn run(
        &mut self,
        chat: &ChatInfo,
        peer: PeerRef,
        topics: &[Topic],
        root: Option<&Path>,
        progress: ProgressFn<'_>,
        cancel: &Cancel,
    ) -> Result<ExportResult, ExportError> {
        let mut state = RunState {
            sinks: HashMap::new(),
            result: ExportResult {
                root: root.map(Path::to_path_buf),
                ..Default::default()
            },
            split: self.settings.split_topics && chat.is_forum,
            opened: false,
        };
        let body = self
            .export(chat, peer, topics, root, progress, cancel, &mut state)
            .await;
        // Nothing to drain before the outputs exist: no file is open and no
        // batch has begun, and an index written now would list no topics.
        let body = match body {
            Err(e) if !state.opened && state.sinks.is_empty() => return Err(e),
            body => body,
        };
        let committed = self
            .close_all(&mut state, root, chat, topics, progress)
            .await;
        let finished = match body {
            Ok(finished) => finished,
            Err(e) => {
                // Reported, not returned: the run is already failing with an
                // error of its own, and that one matters more.
                if let Err(c) = committed {
                    progress(Progress::Log(format!("database: committing: {c}")));
                }
                return Err(e);
            }
        };
        // **A batch that did not commit is a run that did not finish.** This
        // was only logged, and the run then reported a clean finish with
        // counts that included every row the dropped transaction took with it,
        // and wrote the run row that says the batch above it landed.
        committed?;
        // After `close_all`, which commits: the run row is the record that the
        // batch above it landed, so writing it inside the transaction it
        // describes would make it disappear with everything else on a crash.
        let result = &state.result;
        if let (Some(store), Some(run_id)) = (&self.store, finished.run_id) {
            store
                .finish_run(
                    run_id,
                    result.db_new,
                    result.db_changed,
                    result.db_deleted,
                    result.db_blobs,
                    result.reached_end,
                    finished.seen_at,
                )
                .await?;
        }
        progress(Progress::Messages {
            chat_id: chat.id,
            done: finished.done,
            total: finished.reported_total,
        });
        Ok(state.result)
    }
}

/// What every exit from [`ChatExporter::run`] has to close, kept outside the
/// body so the body can return from anywhere.
struct RunState {
    sinks: HashMap<i64, TopicSink>,
    result: ExportResult,
    split: bool,
    /// Every sink exists. Before this — and with no sink yet — there is
    /// nothing to close and no batch to commit, and `close_all` would write an
    /// index of no topics.
    opened: bool,
}

/// What the run row and the last progress report need from a body that
/// reached its end.
struct Finished {
    run_id: Option<i64>,
    seen_at: i64,
    done: usize,
    reported_total: i64,
}

/// A database-only run's scratch tree, removed when this is dropped.
///
/// **On every exit, not only the one that falls through.** The removal sat at
/// the end of the media pass under a comment saying it ran whatever happened,
/// and a Stop or an error mid-pass left every file downloaded so far — someone's
/// photos, in `Exports/`, under a name that looks like a mistake — until that
/// chat next synced to the end, which for a chat never synced again is never.
struct ScratchTree(PathBuf);

impl Drop for ScratchTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Open this chat's database, and **be sure it is this chat's**.
///
/// `archive_at` is a file the caller already found — see
/// [`ChatExporter::sync_into`]. A free function over the two settings it reads,
/// so the clash rule below can be tested without a Telegram client.
///
/// The name is the chat's, sanitised the same way a folder's is, so a
/// re-run finds the file the last run wrote and syncs into it. That is the
/// whole point of Database mode, and it is why this is not
/// [`unique_dir`]: a `(2)` suffix handed out on a clash would make every
/// run a fresh archive.
///
/// Which leaves the clash itself. Two chats can sanitise to one name, and
/// putting both in one file is precisely what one-database-per-chat exists
/// to stop. So the plain name is tried first and kept unless the file turns
/// out to hold somebody else, in which case the chat id joins the name —
/// and it goes on joining it on every later run, because the file it
/// collided with still holds that other chat.
///
/// **An unopenable database fails this chat, not the queue.** It used to
/// fail the queue, and that was right when there was one file: every later
/// chat would have hit the same locked file. With a file each, the next
/// chat has every chance of working.
///
/// **Each database has a folder of its own**, `<chat>/<chat>.sqlite`, so
/// the `-wal` and `-shm` files SQLite keeps beside it stay with it rather
/// than scattering across `Exports/`.
async fn open_archive(
    output_dir: &Path,
    archive_at: Option<&Path>,
    chat: &ChatInfo,
) -> Result<(tgx_archive::Store, PathBuf), ExportError> {
    if let Some(path) = archive_at {
        let store = tgx_archive::Store::open(path).await?;
        // The caller found this file holding this chat; one holding
        // another is a mix-up, and writing into it is the one thing a
        // file per chat exists to prevent.
        if store.holds_another_chat(chat.id).await? {
            return Err(ExportError::Settings(format!(
                "{} holds another chat, not {} (id {})",
                path.display(),
                chat.title,
                chat.id
            )));
        }
        return Ok((store, path.to_path_buf()));
    }
    let base = tgx_media::topics::sanitize_component(&chat.title, "chat");
    let path = archive_path(output_dir, &base)?;
    let store = tgx_archive::Store::open(&path).await?;
    if !store.holds_another_chat(chat.id).await? {
        return Ok((store, path));
    }
    // Dropped before the second is opened: two live connections to two
    // files is not a problem, but leaving one open on a file this chat has
    // decided not to use is a handle nothing will close until the next
    // chat replaces it.
    drop(store);
    let distinct = archive_path(output_dir, &format!("{base} ({})", chat.id))?;
    Ok((tgx_archive::Store::open(&distinct).await?, distinct))
}

impl<'a> ChatExporter<'a> {
    /// The body of [`Self::run`]: everything but the closing.
    ///
    /// **It returns from anywhere and closes nothing.** What it opened is in
    /// `state`, and `run` drains that whatever comes back — so a `?` here is
    /// an exit like any other, not one that skips the commit.
    #[allow(clippy::too_many_arguments)]
    async fn export(
        &mut self,
        chat: &ChatInfo,
        peer: PeerRef,
        topics: &[Topic],
        root: Option<&Path>,
        progress: ProgressFn<'_>,
        cancel: &Cancel,
        state: &mut RunState,
    ) -> Result<Finished, ExportError> {
        let started = std::time::Instant::now();
        let detail = detail_wanted();
        // **This run's, and only this run's.** The window keeps one exporter
        // for a whole queue; left in place, one chat's file would be opened
        // for the next, which `open_archive` refuses as a mix-up.
        let archive_at = self.archive_at.take();
        let RunState {
            sinks,
            result,
            split,
            opened,
        } = state;
        let split = *split;
        // **This chat's tally, on a book that outlives it.** The names mean the
        // same thing in every chat, so the book is kept for the whole queue;
        // who `own_names` touched is this chat's alone. Left running, the
        // seventh chat of a queue reported 300,410 contacts.
        self.names.aliased = Default::default();
        self.faces = Default::default();
        self.unconverted = Default::default();
        // **Classic or Database — the two are a choice, not a set of ticks.**
        //
        // Classic writes Desktop's folders and re-reads the chat from the
        // beginning every time, because it is producing a complete standalone
        // export. Database writes one accumulating file, holds the media inside
        // it, and syncs. Letting them run together meant paying for a full
        // history read on every run and calling the result incremental, which
        // is the worst of both and was the first thing to go.
        //
        // `root` is `None` in Database mode, so `files` and `db` are always
        // opposites; both names are kept because the code below reads better
        // saying which of the two facts it depends on.
        let db = self.settings.export_db;
        let files = root.is_some();
        debug_assert_eq!(db, !files, "Classic and Database are exclusive");
        // Before anything is opened or written: a date that does not parse is
        // refused, not read as "the whole chat". `None` for every database run
        // — see `Settings::date_range`.
        let range = self.settings.date_range().map_err(ExportError::Settings)?;
        result.ranged = range.is_some();
        // **This chat's own file, opened here rather than once per queue.**
        // The assignment drops the previous chat's connection, so exactly one
        // is open at a time and the file the last chat wrote is released before
        // this one starts. See [`open_archive`].
        self.store = if db {
            let (store, path) = open_archive(
                Path::new(&self.settings.output_dir),
                archive_at.as_deref(),
                chat,
            )
            .await?;
            result.database = Some(path);
            Some(store)
        } else {
            None
        };
        // **One timestamp for the whole run.** Every `first_seen`, `last_seen`
        // and `deleted_seen` this chat writes is the same second, so a query
        // asking "what did that export do" gets one answer rather than a smear
        // across however long the chat took.
        let seen_at = chrono::Utc::now().timestamp();

        // **The settings, written down before anything uses them.** Nearly
        // every "why is this export different from the last one" question is
        // answered by one of these, and a log that records the outcome without
        // the configuration that produced it cannot answer any of them.
        let s = self.settings;
        progress(Progress::Log(format!(
            "{} ({}, id {}) -> {}",
            chat.title,
            chat.kind.export_type(chat.public),
            chat.id,
            match root {
                Some(r) => r.display().to_string(),
                None => self
                    .store
                    .as_ref()
                    .map(|s| s.path().display().to_string())
                    .unwrap_or_else(|| "nowhere".into()),
            }
        )));
        progress(Progress::Log(format!(
            "settings: media {}, size limit {}, kinds [{}], {} at a time, \
             pages of {}, link previews {}, roster {}",
            on_off(s.download_media),
            match s.size_limit_bytes() {
                Some(b) => format!("{} MB", b / (1024 * 1024)),
                None => "none".into(),
            },
            s.media_kinds.join(", "),
            s.download_concurrency,
            s.page_size,
            on_off(s.link_previews),
            on_off(s.member_roster),
        )));

        // A chat the list already counted costs no extra request. `0` is a
        // count — an empty chat — hence the `is_none` test rather than a falsy
        // one.
        let known = match chat.message_count {
            Some(n) => {
                progress(Progress::Log(format!(
                    "count: {n} messages, already known from the list — no request"
                )));
                Some(n)
            }
            None => {
                let mut probe = self.client.iter_messages(peer);
                match probe.total().await {
                    Ok(n) => {
                        progress(Progress::Log(format!(
                            "count: {n} messages, in {:.1}s",
                            started.elapsed().as_secs_f64()
                        )));
                        Some(n as i64)
                    }
                    Err(e) => {
                        // A count we could not get is not a reason to abandon
                        // the export; it only costs the progress bar.
                        progress(Progress::Log(format!(
                            "could not count {}: {}",
                            chat.title,
                            classify(&e)
                        )));
                        None
                    }
                }
            }
        };
        // **The request is what is conditional, not the report.** A chat whose
        // count the list already knew used to skip this too, so the queue row
        // never learnt its size and its progress bar contributed nothing for
        // the whole of the chat in flight — with the number sitting right there
        // in the parameter. A count we *failed* to get is still not published:
        // it is `None` here, not `0`, and sending `Total { total: 0 }` would
        // paint "0 messages" over a channel of ten thousand that rate-limited.
        //
        // **A windowed run publishes no total**, because the chat's size is
        // not that run's denominator: a sync reading the newest 500 of 6,643
        // would fill 8% of a bar and stop, which reads as a failed export. The
        // row shows a bare counter instead, exactly as an uncounted chat does.
        // `windowed` is not known until the archive is consulted a few lines
        // below, so the decision is deferred to there.
        let total = known.unwrap_or(0);
        result.expected = total;

        // **"Folder" only where one is written.** A database-only run records
        // each message's topic and makes no folder at all, and these lines
        // said "one folder each" on every chat of a twelve-chat queue.
        if split {
            progress(Progress::Log(format!(
                "forum: {} topics, {} — {}",
                topics.len(),
                if files {
                    "one folder each"
                } else {
                    "each message filed under its own"
                },
                topics
                    .iter()
                    .map(|t| t.title.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        } else if chat.is_forum {
            progress(Progress::Log(
                if files {
                    "forum, but split_topics is off: everything into one folder"
                } else {
                    "forum, but split_topics is off: no message's topic is recorded"
                }
                .into(),
            ));
        } else {
            progress(Progress::Log(
                if files {
                    "not a forum: one folder"
                } else {
                    "not a forum"
                }
                .into(),
            ));
        }
        // `chat.public`, not `true`. Hardcoding it made the `false` arm of
        // `export_type` unreachable in production, so every export claimed
        // `public_supergroup` — including the invite-link-only groups this tool
        // is mostly used on.
        let export_type = chat.kind.export_type(chat.public);

        // **Before the sinks, because it goes in their headers.** One request
        // for the description, counts, pinned message and permanent invite,
        // and one more — admin-only, silent when refused — for the full invite
        // list. Both switches defaulted to on and were read by nothing, so an
        // export recorded nothing at all about the group it came from.
        let mut tally = Enrichment::default();
        let mut chat_head = enrich::fetch_chat_info(
            self.client,
            peer,
            self.settings,
            &mut tally,
            cancel,
            |seconds| progress(Progress::FloodWait { seconds }),
        )
        .await;
        let invites = enrich::fetch_invites(
            self.client,
            peer,
            self.settings,
            &mut tally,
            cancel,
            |seconds| progress(Progress::FloodWait { seconds }),
        )
        .await;
        if !invites.is_empty() {
            chat_head.insert("invite_links".into(), Value::Array(invites.clone()));
        }
        result.has_invite_link = !invites.is_empty() || chat_head.contains_key("invite_link");
        if !chat_head.is_empty() {
            progress(Progress::Log(format!(
                "chat details: {} ({} invite link(s))",
                chat_head
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                invites.len()
            )));
        }

        // --- enrichment, before the read ------------------------------------
        // **Before the sinks**, not merely before the read. The roster's names
        // have to reach the very first message, and what it found — how many,
        // and whether that was all of them — belongs in every header this
        // export is about to write.
        if self.settings.member_roster {
            let roster = enrich::fetch_participants(
                self.client,
                peer,
                self.settings,
                &mut tally,
                cancel,
                |seconds| progress(Progress::FloodWait { seconds }),
            )
            .await;
            result.members = roster.members.len();
            result.members_complete = roster.complete;
            // By person: a member who also posts is one contact, not two.
            self.names.aliased.absorb(&roster.aliased);
            progress(Progress::Log(format!(
                "roster: {} members, {} — {} extra request(s), {:.1}s in",
                roster.members.len(),
                if roster.complete {
                    "complete"
                } else {
                    "CAPPED"
                },
                tally.requests,
                started.elapsed().as_secs_f64()
            )));
            // **Everything the roster learned, not the display name twice.**
            // This used to reach into `names` and `html` by hand and write the
            // same string into both, which left the userpic letters and the
            // name colour unset for anyone the message stream never carried —
            // and the HTML then derived initials by splitting the display name,
            // the one rule Desktop provably does not use. See `Roster::book`.
            self.names.absorb(&roster.book);
            self.faces.extend(&roster.faces);
            if !roster.members.is_empty() {
                if let Some(root) = root {
                    let body = serde_json::to_string_pretty(&roster.to_json())
                        .unwrap_or_else(|_| "{}".into());
                    std::fs::create_dir_all(root)?;
                    std::fs::write(root.join("participants.json"), body)?;
                }
                // **The database keeps ex-members.** `participants.json` is a
                // snapshot of who is in the chat now and is rewritten whole
                // every export; the table is who has ever been seen in it,
                // which is the question an archive gets asked. Written whether
                // or not a folder was, because the roster was fetched either
                // way — gating it on `root` would have made "tick only
                // Database" quietly drop the member list.
                if let Some(store) = &self.store {
                    for member in &roster.members {
                        // `"user1234"`, the same shape a message's `from_id`
                        // carries, so the two tables join.
                        let Some(key) = member.get("id").and_then(Value::as_str) else {
                            continue;
                        };
                        store
                            .upsert_participant(chat.id, key, member, seen_at)
                            .await?;
                    }
                }
            }
            if !roster.complete {
                progress(Progress::Log(
                    "the member list is incomplete — Telegram stopped serving it".into(),
                ));
            }
            // In the header as well as the file, because a reader with only
            // `result.json` in front of them otherwise cannot tell a roster
            // that was capped from one that was whole.
            if self.settings.chat_metadata {
                chat_head.insert("members_listed".into(), json!(roster.members.len()));
                chat_head.insert("members_complete".into(), json!(roster.complete));
            }
        }

        // Pre-create a sink per topic so the folder names are stable and the
        // index can list them even if a topic turns out empty.
        // Where this chat's media lands when there is no export folder: a
        // scratch tree the pool downloads into and the ingest deletes. **Per
        // topic**, one level down, because `MediaNames` is per folder and two
        // topics both hand out `photos/photo_1.jpg`.
        let scratch = Path::new(&self.settings.output_dir)
            .join(".tgx-scratch")
            .join(chat.id.to_string());
        // Removed on every way out of this function — see `ScratchTree`.
        let scratch_tree = (!files).then(|| ScratchTree(scratch.clone()));

        if split {
            for t in topics {
                let dir = match root {
                    Some(root) => root.join(t.dirname()),
                    None => scratch.join(t.id.to_string()),
                };
                // **All of it, because none of it costs a request.** The
                // forum listing hands 22 fields over with the title and we
                // were keeping one. Who opened a topic and when is part of
                // what the topic is, and the folder name records neither.
                let mut head = topic_head(t);
                // Every topic folder is a standalone export, so each carries
                // the chat's details rather than one of them holding it.
                for (k, v) in &chat_head {
                    head.insert(k.clone(), v.clone());
                }
                // The same `head` either way: in a database-only run it is
                // what the topic row records, so a folder export made later
                // carries the header this run already knew.
                if let Some(store) = &self.store {
                    store
                        .upsert_topic(chat.id, t.id, &t.title, &head, seen_at)
                        .await?;
                }
                let output = match root {
                    Some(_) => Some(Output::new(
                        &dir,
                        &t.title,
                        export_type,
                        chat.id,
                        self.settings,
                        Some("../export_results.html".to_string()),
                        Some(head),
                    )?),
                    None => None,
                };
                sinks.insert(
                    t.id,
                    TopicSink {
                        output,
                        dir,
                        media: MediaNames::new(),
                        title: t.title.clone(),
                        jobs: Vec::new(),
                        stored: 0,
                    },
                );
            }
        } else {
            if let Some(store) = &self.store {
                store
                    .upsert_topic(chat.id, GENERAL_TOPIC_ID, &chat.title, &chat_head, seen_at)
                    .await?;
            }
            let dir = match root {
                Some(root) => root.to_path_buf(),
                None => scratch.join(GENERAL_TOPIC_ID.to_string()),
            };
            let output = match root {
                Some(root) => Some(Output::new(
                    root,
                    &chat.title,
                    export_type,
                    chat.id,
                    self.settings,
                    None,
                    (!chat_head.is_empty()).then(|| chat_head.clone()),
                )?),
                None => None,
            };
            sinks.insert(
                GENERAL_TOPIC_ID,
                TopicSink {
                    output,
                    dir,
                    media: MediaNames::new(),
                    title: chat.title.clone(),
                    jobs: Vec::new(),
                    stored: 0,
                },
            );
        }
        *opened = true;

        // --- how much of the history this run reads --------------------------
        //
        // Decided by the formats, not by a mode switch. With a folder being
        // written the run walks the whole chat anyway, so the database is
        // filled from that pass and every stored message it did not see can be
        // marked deleted. With **only** the database on there is nothing else
        // to write, so the run is a sync: what is new, plus a trailing window
        // for edits and deletions.
        let mut run_id: Option<i64> = None;
        let mut start: i64 = 0;
        // Nothing of this chat archived before the run, so nothing for a
        // re-read to merge with — see the merge in the read loop.
        let mut first_sync = false;
        if let Some(store) = &self.store {
            let (stored_all, stored_live) = store.message_count(chat.id).await?;
            result.db_archived = stored_all as usize;
            first_sync = stored_all == 0;
            let read_whole = store.read_whole(chat.id).await?;
            result.windowed = reads_a_window(db, self.settings.reread_all, read_whole);
            if result.windowed {
                start = store
                    .window_start(chat.id, self.settings.reread_window)
                    .await?;
            }
            progress(Progress::Log(format!(
                "database: {} — {} archived for this chat{}",
                store.path().display(),
                stored_all,
                if stored_all == stored_live {
                    String::new()
                } else {
                    format!(" ({} deleted on Telegram, kept)", stored_all - stored_live)
                }
            )));
            if result.windowed {
                progress(Progress::Log(format!(
                    "database: syncing from #{start} (the last {} archived) for edits and \
                     deletions — older deletions need \"Re-read the whole history\"",
                    self.settings.reread_window
                )));
            } else if db {
                // Say *why*: the causes look identical in the log otherwise,
                // and a "Re-read the whole history" left ticked reads as the
                // window being ignored.
                progress(Progress::Log(format!(
                    "database: reading the whole history ({}), so every deletion is noticed",
                    if stored_all == 0 {
                        "nothing archived yet"
                    } else if !read_whole {
                        "no full read of this chat has finished yet"
                    } else {
                        "\"Re-read the whole history\" is on"
                    }
                )));
            }
            let record = serde_json::to_string(&self.settings.without_credentials())
                .unwrap_or_else(|_| "{}".into());
            store
                .upsert_chat(chat.id, &chat.title, export_type, seen_at)
                .await?;
            run_id = Some(
                store
                    .start_run(
                        chat.id,
                        if result.windowed { "window" } else { "full" },
                        root,
                        &record,
                        seen_at,
                    )
                    .await?,
            );
            store.begin_batch().await?;
        }
        // **A date range starts the walk at its first day** rather than reading
        // years of history to throw it away. The newest message *before* that
        // day is asked for — `offset_date` returns what is older than it — and
        // the oldest-first walk then reads every id after it, exactly as a
        // windowed sync starts from its window. A probe that fails costs only
        // speed: the walk starts at the beginning and the date check below
        // drops what is outside.
        if let Some(r) = range {
            if let Some(from) = r.from {
                let mut probe = self
                    .client
                    .iter_messages(peer)
                    .offset_date(from.clamp(0, i32::MAX as i64) as i32)
                    .limit(1);
                match probe.next().await {
                    Ok(Some(before)) => start = before.id() as i64,
                    Ok(None) => {}
                    Err(e) => progress(Progress::Log(format!(
                        "could not find where the range starts ({}); reading from the \
                         beginning and skipping what is earlier",
                        classify(&e)
                    ))),
                }
            }
            progress(Progress::Log(format!(
                "date range: {} to {}",
                day_or(&self.settings.date_from, "the beginning"),
                day_or(&self.settings.date_until, "now"),
            )));
        }
        // See the comment where `known` is computed: a windowed run has no
        // denominator to publish, and nor does a ranged one — the chat's size
        // is not the size of a month of it.
        if let (Some(n), false) = (known, result.short_by_design()) {
            progress(Progress::Total {
                chat_id: chat.id,
                total: n,
            });
        }
        // What the read loop reports against. A windowed run has no total, so
        // its rows carry a counter and no bar.
        let reported_total = if result.short_by_design() { 0 } else { total };

        // --- the single pass ------------------------------------------------
        progress(Progress::Log(format!(
            "reading history oldest first{}",
            if reported_total > 0 {
                format!(", {reported_total} expected")
            } else {
                String::new()
            }
        )));
        // Telegram's message ids are 32-bit; the archive stores them as
        // `INTEGER`, so the window start comes back wider than the cursor.
        let mut offset_id: i32 = start as i32;
        // Every id this run saw, for the deletion sweep at the end.
        let mut seen: HashSet<i64> = HashSet::new();
        // File ids already queued for download this run. `has_blob` cannot
        // answer this: nothing is written to `blobs` until the pool has run, so
        // two messages carrying the same file would both pass the check and the
        // file would be fetched twice.
        let mut queued_files: HashSet<(i64, &'static str)> = HashSet::new();
        let mut stalled: u32 = 0;
        let mut done = 0usize;
        let stride = progress_stride(reported_total);

        'resume: loop {
            // Checked here as well as per message so a cancel during a rate
            // limit is not held until the next message arrives — after a
            // two-minute wait the loop comes back to the top of `'resume`, not
            // to the top of a message.
            if cancel.is_cancelled() {
                return Err(ExportError::Cancelled);
            }

            // **`start`, not zero.** A windowed run begins with a non-zero
            // cursor by design, and testing against zero made its very first
            // pass announce "resuming from message 6120 (0 written so far)" —
            // a resume that had not happened, immediately after the line that
            // already said where the sync was starting.
            if offset_id as i64 != start {
                progress(Progress::Log(format!(
                    "resuming from message {offset_id} ({done} written so far)"
                )));
            }
            let mut iter = self
                .client
                .iter_messages(peer)
                .reverse(true)
                .offset_id(offset_id);

            loop {
                // Per message, because a chat can hold tens of thousands and
                // anything coarser makes Stop take as long as a page fetch.
                // The partial export is kept, closed and complete as far as it
                // goes; `result.complete()` is what tells it apart from a whole
                // one.
                if cancel.is_cancelled() {
                    return Err(ExportError::Cancelled);
                }
                match iter.next().await {
                    Ok(Some(msg)) => {
                        // Progress: a wait that moved the cursor is not a stall.
                        stalled = 0;
                        offset_id = msg.id();
                        // Past the range's last day is the end of this
                        // export, by the same route Telegram running out is.
                        // Before its first day only happens when the probe
                        // above could not say where that was.
                        if let Some(r) = range {
                            let at = msg.date().timestamp();
                            if r.until.is_some_and(|u| at > u) {
                                break 'resume;
                            }
                            if !r.holds(at) {
                                continue;
                            }
                        }
                        // **Learn the sender before converting the message.**
                        // The roster was the only source of names, so anyone
                        // who posted and then left the group had no name at
                        // all: 206 fields across a live export came out as the
                        // empty string, with a perfectly correct `from_id`
                        // beside them. Telegram sends the sender's user object
                        // with the page that carries their message — grammers
                        // keeps it on `Message` — and we were discarding it.
                        // With the roster switched off this was every name in
                        // the export, not merely the ex-members'.
                        self.learn_peers(&msg);
                        let sink_id = if split {
                            self.route(&msg, topics)
                        } else {
                            GENERAL_TOPIC_ID
                        };
                        // Resolve the key first: a message pointing at a
                        // topic we never listed still has to land somewhere.
                        let key = if sinks.contains_key(&sink_id) {
                            sink_id
                        } else {
                            GENERAL_TOPIC_ID
                        };
                        // **Before the conversion, not after.** The extra
                        // requests replace what the message itself carries —
                        // the three-name reaction sample and a `min` poll —
                        // so a converter that had already run would have
                        // written the short version.
                        let extra = self
                            .enrich_message(&msg, peer, &mut tally, progress, cancel)
                            .await;
                        let mut db_verdict = None;
                        if let Some(sink) = sinks.get_mut(&key) {
                            let before = sink.jobs.len();
                            // **The payload is built the same way in a
                            // database-only run**, through this topic's own
                            // `MediaNames`, so the metadata keys and the file
                            // paths are what a folder export would have
                            // written. Only the writing is skipped.
                            let payload =
                                self.payload(&msg, &extra, &mut sink.media, &mut sink.jobs);
                            sink.stored += 1;

                            // --- the database -------------------------------
                            if let Some(store) = &self.store {
                                let id = msg.id() as i64;
                                let first_sight = seen.insert(id);
                                // `_p` is presentation for the HTML writer and
                                // nothing renders from the database, so it is
                                // stripped here for the same reason
                                // `Output::add` strips it for `result.json`.
                                let body: Map<String, Value> = payload
                                    .iter()
                                    .filter(|(k, _)| k.as_str() != "_p")
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect();
                                // **No lookup on a first sync.** An archive
                                // that held nothing of this chat when the run
                                // began holds only what this run merged, so the
                                // stored payload was asked for 450,000 times to
                                // be told `None`. A message the walk meets twice
                                // — a resume re-reading its cursor — is the one
                                // case it has, and `seen` already knows it.
                                let stored = if first_sync && first_sight {
                                    None
                                } else {
                                    store.get(chat.id, id).await?
                                };
                                let merged = match stored {
                                    Some(old) => tgx_archive::merge_volatile(&old.payload, &body),
                                    None => body,
                                };
                                // `None` when the run could not resolve
                                // topics: a forum exported unsplit calls
                                // everything General, and that must not
                                // overwrite what a split run learned.
                                let topic = split.then_some(key);
                                let what =
                                    store.merge(chat.id, id, topic, &merged, seen_at).await?;
                                match what {
                                    tgx_archive::Merge::Inserted => result.db_new += 1,
                                    tgx_archive::Merge::Changed { .. } => result.db_changed += 1,
                                    tgx_archive::Merge::Unchanged => {}
                                }
                                db_verdict = Some(what);
                                // A batch per couple of hundred messages: a
                                // crash costs a batch rather than a chat, and
                                // six thousand un-batched inserts is six
                                // thousand fsyncs.
                                if done.is_multiple_of(200) {
                                    store.commit_batch().await?;
                                    store.begin_batch().await?;
                                }
                            }

                            if detail {
                                progress(Progress::Detail(describe(
                                    &payload,
                                    &sink.title,
                                    sink.jobs.len() - before,
                                    db_verdict,
                                )));
                            }
                            // A `?` is safe here only because `run` drains
                            // whatever this returns. When every exit closed by
                            // hand, this was the one that did not: `Drop` kept
                            // the JSON valid, but the index
                            // (`export_results.html`) was never written and the
                            // empty-folder pruning never ran — the dead
                            // back-link a previous audit closed.
                            if let Some(out) = sink.output.as_mut() {
                                out.add(&payload)?;
                            }

                            // **In a database-only run the only reason to fetch
                            // a file is that its bytes are not archived yet.**
                            // A folder run keeps every job, because the folder
                            // has to be complete whatever the database already
                            // holds.
                            // See [`link_and_filter`].
                            if let Some(store) = &self.store {
                                let fresh = sink.jobs.split_off(before);
                                sink.jobs.extend(
                                    link_and_filter(store, chat.id, fresh, &mut queued_files)
                                        .await?,
                                );
                            }
                        }
                        done += 1;
                        result.messages += 1;
                        if done.is_multiple_of(stride) {
                            progress(Progress::Messages {
                                chat_id: chat.id,
                                done,
                                total: reported_total,
                            });
                        }
                    }
                    Ok(None) => break 'resume,
                    // A server error only gets here once `client::Patient` has
                    // re-sent this page three times. Ending the chat on one
                    // cost 74,000 messages of 122,487, and a dropped
                    // connection ended it the same way. Resumed from the
                    // cursor, against one no-progress budget.
                    Err(e) => {
                        let e = classify(&e);
                        let Some(pause) = resume_after(&e) else {
                            return Err(ExportError::Invocation(e.to_string()));
                        };
                        stalled += 1;
                        if stalled >= MAX_STALLED_WAITS {
                            // `run` closes what we have before giving up,
                            // or the buffered writes would be lost.
                            return Err(if e.is_transient() {
                                ExportError::Stalled { waits: stalled }
                            } else {
                                ExportError::Invocation(format!(
                                    "{e} — {stalled} times with no message in between"
                                ))
                            });
                        }
                        progress(if e.is_transient() {
                            Progress::FloodWait {
                                seconds: pause.as_secs(),
                            }
                        } else {
                            Progress::Log(format!("{e} — trying again in {}s", pause.as_secs()))
                        });
                        sleep_in_slices_until(pause, cancel).await;
                        continue 'resume;
                    }
                }
            }
        }

        // --- what Telegram no longer has --------------------------------------
        //
        // **Only here**, which is the one place reached by the loop leaving via
        // `Ok(None)`. Every other exit — cancelled, stalled, a wire error —
        // returns from inside the loop, and none of them can tell "Telegram no
        // longer has it" from "we never got that far". Marking on one of those
        // would write a deletion date across most of a chat.
        result.reached_end = true;
        if let Some(store) = &self.store {
            result.db_deleted = store
                .mark_unseen_deleted(chat.id, start, &seen, seen_at)
                .await?;
            let (archived, _) = store.message_count(chat.id).await?;
            result.db_archived = archived as usize;
            progress(Progress::Log(format!(
                "database: +{} new, {} changed, {} deleted on Telegram (kept) — {} archived",
                result.db_new, result.db_changed, result.db_deleted, result.db_archived
            )));
            // **Which ones**, not only how many. "3 deleted" is the start of a
            // question, and the database is the one place the answer is kept.
            // Ids and dates only — see `Store::changes_at`.
            if result.db_deleted > 0 || result.db_changed > 0 {
                let (deleted, changed) = store.changes_at(chat.id, seen_at).await?;
                for line in change_report(&deleted, &changed) {
                    progress(Progress::Log(line));
                }
            }
        }

        // Messages queued to send later are in no history, so they get their
        // own file beside the export rather than being mixed into it.
        //
        // **Not fetched at all without a folder to put them in.** The database
        // has no table for them: they are not messages that happened, they are
        // messages that might, and merging them into `messages` would have the
        // next sync mark every one of them deleted the moment it was sent for
        // real. Asking Telegram for a list nothing can record is a request
        // spent on nothing. Recorded in ROADMAP as still open.
        let queued = if files {
            enrich::fetch_scheduled(
                self.client,
                peer,
                self.settings,
                &mut tally,
                cancel,
                |seconds| progress(Progress::FloodWait { seconds }),
            )
            .await
        } else {
            Vec::new()
        };
        if !queued.is_empty() {
            let rows: Vec<Value> = queued
                .iter()
                .map(|m| match m {
                    tl::enums::Message::Message(m) => Value::Object(base_message(m, &self.names)),
                    tl::enums::Message::Service(sm) => Value::Object(base_service(sm, &self.names)),
                    tl::enums::Message::Empty(e) => json!({ "id": e.id }),
                })
                .collect();
            let body = json!({ "count": rows.len(), "messages": rows });
            match serde_json::to_string_pretty(&body)
                .map_err(std::io::Error::other)
                .and_then(|b| {
                    // Unreachable without a folder: `queued` is empty then.
                    let root = root.unwrap_or(Path::new("."));
                    std::fs::write(root.join("scheduled.json"), b)
                }) {
                Ok(()) => progress(Progress::Log(format!(
                    "scheduled: {} message(s) -> scheduled.json",
                    rows.len()
                ))),
                Err(e) => progress(Progress::Log(format!("scheduled.json: {e}"))),
            }
        }

        // **Reported even when it is zero.** On an account with no contacts in
        // the chat this option legitimately changes nothing, which looks
        // exactly like a switch that does nothing — the failure this codebase
        // has had five of.
        if self.settings.own_names {
            result.aliased = self.names.aliased.counts();
            let (replaced, kept) = result.aliased;
            // A `\` at the end of the first line, not a bare line break: without
            // it the next line's indentation became part of the sentence, and
            // every one of these carried eighteen spaces in the middle.
            progress(Progress::Log(format!(
                "own names: {replaced} contact(s) written as their @handle, \
                 {kept} kept under your name for want of one"
            )));
        }
        if !self.unconverted.is_empty() {
            progress(Progress::Log(format!(
                "not converted, their text kept without what was attached: {}",
                self.unconverted
                    .iter()
                    .map(|(kind, n)| format!("{n} × {kind}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        result.extra_requests += tally.requests;
        result.enrich_deferred += tally.deferred;
        progress(Progress::Log(format!(
            "read {done} messages in {:.1}s{}",
            started.elapsed().as_secs_f64(),
            // Not for a windowed run: reading the newest few hundred is what
            // it set out to do, and "14355 SHORT" over a sync that worked
            // reads as the failure this line exists to name.
            if !result.short_by_design() && total > 0 && (done as i64) < total {
                format!(" — {} SHORT of the {total} expected", total - done as i64)
            } else {
                String::new()
            }
        )));

        // --- the media pass -------------------------------------------------
        // After the read loop, not during it: the read is bounded by Telegram's
        // paging and the downloads are bounded by the pool, so overlapping them
        // buys little and costs a much harder cancel path.
        //
        // Cancelled before the first byte is fetched, the text export is
        // already whole — so this returns the JSON and HTML rather than
        // throwing them away for the sake of the media nobody waited for.
        if cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        // **Everything read is committed before the first download.** Left
        // open, the transaction held the write lock and the last messages of
        // the read for as long as the downloads took, and a crash in those
        // hours lost them and the deletion marks.
        if let Some(store) = &self.store {
            store.commit_batch().await?;
        }
        // In topic order, so the transcript names the folders the same way on
        // every run.
        let media_order: Vec<i64> = {
            let mut ids: Vec<i64> = sinks.keys().copied().collect();
            ids.sort();
            ids
        };
        // The chat's totals, for `Stage::Files`: the pool counts one batch, and
        // a forum's files arrive in one batch per topic.
        let files_total: usize = sinks.values().map(|s| s.jobs.len()).sum();
        let bytes_total: i64 = sinks
            .values()
            .flat_map(|s| s.jobs.iter().map(|j| j.job.size))
            .sum();
        let (mut files_before, mut bytes_before) = (0usize, 0i64);
        for id in media_order {
            // The folder's name and root are lifted out of the map so the
            // borrow ends here.
            let Some((dir, title, jobs)) = sinks.get_mut(&id).map(|sink| {
                (
                    sink.dir.clone(),
                    sink.title.clone(),
                    std::mem::take(&mut sink.jobs),
                )
            }) else {
                continue;
            };
            if jobs.is_empty() {
                continue;
            }
            // Between batches, which is as fine-grained as a cancel gets here:
            // `run_all` puts the whole folder onto the pool at once, and
            // interrupting it mid-flight would leave part-written files that
            // the HTML already links to.
            if cancel.is_cancelled() {
                return Err(ExportError::Cancelled);
            }
            let queued = jobs.len();
            let expected: i64 = jobs.iter().map(|j| j.job.size).sum();
            progress(Progress::Log(format!(
                "{title}: fetching {queued} files ({}) — {} at a time",
                human_bytes(expected),
                self.settings.download_concurrency
            )));
            if detail {
                for j in &jobs {
                    progress(Progress::Detail(format!(
                        "  queue #{} {} ({})",
                        j.job.message_id,
                        j.job.dest,
                        human_bytes(j.job.size)
                    )));
                }
            }
            // What the archive needs about each job, taken before the pool
            // consumes them. Cloning the jobs themselves would copy every
            // stripped thumbnail's bytes for nothing.
            let ingest: Vec<Ingest> = if self.store.is_some() {
                jobs.iter().map(Ingest::of).collect()
            } else {
                Vec::new()
            };

            let batch_started = std::time::Instant::now();
            // Drained while the pool runs, so the lines arrive during the
            // batch rather than in a burst after it.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let pool = download::run_all(
                self.client,
                &dir,
                jobs,
                // The pool needs the peer because a file reference can only be
                // replaced by re-reading the message that carried it, and
                // every reference in this batch was captured before the read
                // above finished. See `download::refreshed_media`.
                download::Refresh {
                    peer,
                    link_previews: self.settings.link_previews,
                },
                self.settings.download_concurrency,
                Some(tx),
                cancel,
            );
            tokio::pin!(pool);
            // The pool's counts are this batch's; the chat's are these plus
            // the batches before it.
            let rebase = |p: Progress| match p {
                Progress::Stage(Stage::Files { done, bytes, .. }) => {
                    Progress::Stage(Stage::Files {
                        done: files_before + done,
                        total: files_total,
                        bytes: bytes_before + bytes,
                        expected: bytes_total,
                    })
                }
                p => p,
            };
            progress(Progress::Stage(Stage::Files {
                done: files_before,
                total: files_total,
                bytes: bytes_before,
                expected: bytes_total,
            }));
            let tally = loop {
                tokio::select! {
                    t = &mut pool => break t,
                    Some(p) = rx.recv() => progress(rebase(p)),
                }
            };
            while let Ok(p) = rx.try_recv() {
                progress(rebase(p));
            }
            files_before += queued;
            bytes_before += tally.bytes;
            let secs = batch_started.elapsed().as_secs_f64();
            // **Both numbers count paths.** This said `tally.failed`, which
            // counts *jobs*, directly above a list of the paths that were lost
            // and directly below `fetching {queued} files`, which counts jobs
            // again — so a batch reported "1 failed" and then named two files,
            // and "467 saved, 672 failed" out of 829. Same defect as the
            // chat-level warning that once said 21 over a file listing 42; it
            // was fixed there and not here.
            progress(Progress::Log(format!(
                "{title}: {} saved, {} missing, {} in {:.1}s ({}/s)",
                tally.downloaded,
                tally.missing.len(),
                human_bytes(tally.bytes),
                secs,
                human_bytes((tally.bytes as f64 / secs.max(0.001)) as i64)
            )));
            // Capped, because the transcript is a 2,000-line ring whose whole
            // purpose is that the INCOMPLETE warning can still be scrolled to.
            // A Stop during a 1,781-file folder now records every un-run job as
            // a stated gap, and listing all of them here would flush the very
            // thing the ring exists to keep. The file has the full list.
            const SHOWN: usize = 20;
            for m in tally.missing.iter().take(SHOWN) {
                // With the reason, not just the path. Without it a permanent,
                // hundred-percent-reproducible refusal reads exactly like a
                // flaky network — which is how 21 link-preview photos failed
                // every run of 2026-08-27 without any artifact saying why.
                progress(Progress::Log(format!(
                    "  not saved: {} — {}",
                    m.path, m.reason
                )));
            }
            if tally.missing.len() > SHOWN {
                let rest = tally.missing.len() - SHOWN;
                if files {
                    progress(Progress::Log(format!(
                        "  … and {rest} more — all of them in missing_media.txt"
                    )));
                } else {
                    // No folder, so no missing_media.txt — and this line
                    // promised one. The rest go to tgx.log alone, which keeps
                    // every path without flushing the transcript's ring.
                    for m in tally.missing.iter().skip(SHOWN) {
                        log::info!("  not saved: {} — {}", m.path, m.reason);
                    }
                    progress(Progress::Log(format!(
                        "  … and {rest} more — every one of them in tgx.log"
                    )));
                }
            }
            result.media_downloaded += tally.downloaded;
            result.media_failed += tally.failed;
            result.media_missing += tally.missing.len();
            result.bytes_downloaded += tally.bytes;
            // A dangling reference is worse than a stated gap. Only where there
            // is a folder to leave the note in — a scratch tree is deleted a
            // few lines below, and the transcript already named every file that
            // did not arrive.
            if files {
                if let Err(e) = download::write_missing(&dir, &tally.missing) {
                    progress(Progress::Log(format!("missing_media.txt: {e}")));
                }
            }

            // --- the bytes into the database ---------------------------------
            if let Some(store) = &self.store {
                // Once per batch, not once per job per missing file.
                let missing: HashSet<&str> =
                    tally.missing.iter().map(|m| m.path.as_str()).collect();
                // Nothing to store, or nothing that arrived. A job the pool
                // could not fetch is in `missing`, and reading its `dest`
                // would either fail or — worse — pick up a stale file from an
                // earlier export into the same folder.
                let storable: Vec<&Ingest> = ingest
                    .iter()
                    .filter(|i| i.file_id != 0 && !i.inline && !missing.contains(i.dest.as_str()))
                    .collect();
                let mut uncommitted = 0i64;
                store.begin_batch().await?;
                for (n, item) in storable.iter().enumerate() {
                    progress(Progress::Stage(Stage::Storing {
                        done: n,
                        total: storable.len(),
                    }));
                    // Already archived, by an earlier run or an earlier message
                    // in this one: `already_saved` jobs share their bytes with a
                    // file the folder wrote once, and re-reading them off disk
                    // to hand libsql something it would ignore is pure I/O.
                    if !store.has_blob(item.file_id, item.kind).await? {
                        let path = dir.join(&item.dest);
                        // **The size before the bytes.** A 3 GB video under a
                        // raised size limit was read whole into memory, on the
                        // runtime's thread, for `put_blob` to refuse it.
                        let size = tokio::fs::metadata(&path).await.map(|m| m.len() as i64);
                        let stored = match size {
                            Ok(size) if size > tgx_archive::store::MAX_BLOB => {
                                Err(tgx_archive::Error::TooLarge {
                                    file_id: item.file_id,
                                    size,
                                })
                            }
                            _ => {
                                let bytes = match tokio::fs::read(&path).await {
                                    Ok(b) if !b.is_empty() => b,
                                    read => {
                                        let why = match read {
                                            Ok(_) => "it is empty".to_string(),
                                            Err(e) => e.to_string(),
                                        };
                                        progress(Progress::Log(format!(
                                            "database: {} could not be read back to archive \
                                             it: {why}",
                                            item.dest
                                        )));
                                        continue;
                                    }
                                };
                                store
                                    .put_blob(
                                        item.file_id,
                                        item.kind,
                                        &item.mime_type,
                                        item.file_name.as_deref(),
                                        &bytes,
                                        seen_at,
                                    )
                                    .await
                            }
                        };
                        match stored {
                            Ok(()) => {
                                result.db_blobs += 1;
                                uncommitted += size.as_ref().map_or(0, |s| *s);
                            }
                            // Not fatal: the folder still has it, and the
                            // `media` row still records that the message
                            // had an attachment. An export must not fail on one
                            // enormous video.
                            Err(tgx_archive::Error::TooLarge { size, .. }) => {
                                progress(Progress::Log(format!(
                                    "database: {} is {} — too large to archive, {}",
                                    item.dest,
                                    human_bytes(size),
                                    if files {
                                        "left in the export folder"
                                    } else {
                                        "not saved anywhere"
                                    }
                                )));
                            }
                            Err(e) => return Err(e.into()),
                        }
                        if let Some(thumb) = &item.thumb_dest {
                            match tokio::fs::read(dir.join(thumb)).await {
                                Ok(b) if !b.is_empty() => {
                                    store.put_thumb(item.file_id, item.kind, &b).await?;
                                }
                                _ => {}
                            }
                        }
                    }
                    // **Committed as it goes, not once at the end.** The whole
                    // ingest used to ride one transaction,
                    // so a 3.1 GB chat reached `close_all` with all of it
                    // uncommitted: the commit and the checkpoint behind it
                    // copied 3.2 GB through the log at 16 MB/s on an exFAT
                    // drive, six minutes with nothing on screen. Committed in
                    // slices, the copy happens here, under this loop's count.
                    if uncommitted >= INGEST_COMMIT_BYTES {
                        store.commit_batch().await?;
                        store.begin_batch().await?;
                        uncommitted = 0;
                    }
                }
                // Not left open over the next topic's downloads.
                store.commit_batch().await?;
                progress(Progress::Stage(Stage::Storing {
                    done: storable.len(),
                    total: storable.len(),
                }));
            }
        }

        // **Stopped during the last batch is stopped.** The check above runs
        // between batches, so a run stopped in its last one ended here as a
        // finished read, and the files it skipped were never asked for again.
        if db && cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }

        // **The scratch tree goes here on the way through**, the bytes it held
        // being in the archive by now; every other way out drops the guard
        // where it returns.
        drop(scratch_tree);

        // --- profile pictures, into the database only -----------------------
        // After the read, because the senders are only known by then; Desktop's
        // format has no place for them, so a folder never gets one.
        if let Some(store) = &self.store {
            if self.settings.profile_photos != crate::config::USERPICS_OFF && !cancel.is_cancelled()
            {
                let pics_started = std::time::Instant::now();
                // One transaction for the lot; `close_all` commits it.
                store.begin_batch().await?;
                let t = crate::userpics::sync(
                    self.client,
                    store,
                    chat.id,
                    &self.faces,
                    self.settings,
                    seen_at,
                    cancel,
                )
                .await?;
                progress(Progress::Log(format!(
                    "profile pictures ({}): {} people, {} fetched ({}), {} already held, \
                     {} could not be had — in {:.1}s",
                    self.settings.profile_photos,
                    t.people,
                    t.fetched,
                    human_bytes(t.bytes),
                    t.held,
                    t.failed,
                    pics_started.elapsed().as_secs_f64()
                )));
            }
        }

        Ok(Finished {
            run_id,
            seen_at,
            done,
            reported_total,
        })
    }
}

mod finish;
mod payload;
mod peers;

pub(crate) use finish::{topic_origin, topic_state};

/// How often a read pass reports the messages it has written.
///
/// **One report per percent, and never less often than every ten messages.** A
/// flat every-hundredth told a 60-message chat's row nothing at all: it showed
/// `0` for the entire export and jumped straight to its final count. Reporting
/// every message instead puts one channel send per message on the bridge — 6,643
/// of them for one chat, each one repainting the window — to move a bar by a
/// fraction of a pixel.
///
/// A percent is the finest step a progress bar can actually show, so that is
/// the step. The floor of ten is what keeps a short chat moving, and is the
/// whole rule when `total` is `0` — a count we never got, where there is no bar
/// to fill and only a counter to advance.
fn progress_stride(total: i64) -> usize {
    (total / 100).max(10) as usize
}

/// `DD-MM-YYYY_HH-MM-SS`, the stamp Desktop puts in a synthesised filename.
fn media_stamp(ts: i32) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(ts as i64, 0).single() {
        Some(dt) => dt.format("%d-%m-%Y_%H-%M-%S").to_string(),
        None => String::new(),
    }
}

fn reply_header(h: Option<&tl::enums::MessageReplyHeader>) -> Option<ReplyHeader> {
    match h? {
        tl::enums::MessageReplyHeader::Header(r) => Some(ReplyHeader {
            forum_topic: r.forum_topic,
            reply_to_top_id: r.reply_to_top_id.map(|v| v as i64),
            reply_to_msg_id: r.reply_to_msg_id.map(|v| v as i64),
        }),
        _ => None,
    }
}

/// Sleep in one-second slices, giving up early if `cancel` fires.
///
/// **Not a flat sleep.** The cap is two minutes, and a flat
/// `sleep(Duration::from_secs(120))` swallows a click on Cancel for the whole
/// two minutes. Both this and the progress event above were survivable at the
/// original 20s cap and are not at 120s; raising the cap without them trades a
/// silent data loss for an apparent freeze.
///
/// The slicing is what makes the check possible at all: the flag is read
/// between slices, so Stop costs at most one second here instead of the whole
/// wait. That is the entire reason the loop is not a single `sleep`.
pub async fn sleep_in_slices_until(total: std::time::Duration, cancel: &Cancel) {
    let mut left = total;
    let slice = std::time::Duration::from_secs(1);
    while left > std::time::Duration::ZERO {
        if cancel.is_cancelled() {
            return;
        }
        let step = left.min(slice);
        tokio::time::sleep(step).await;
        left -= step;
    }
}

/// Where the database named `name` lives: `<parent>/<name>/<name>.sqlite`.
///
/// **A file from before the folders is moved in, not left behind.** Builds
/// before this one wrote `<parent>/<name>.sqlite`, and a database that is not
/// found is a database started afresh — the next sync would begin a new
/// archive and lose every deletion and earlier version the old one kept. So
/// the flat file, and its `-wal` and `-shm` with it, moves into the folder
/// when the folder holds no database yet. The WAL is named after the file it
/// belongs to; moving one without the other loses committed pages.
pub(crate) fn archive_path(parent: &Path, name: &str) -> std::io::Result<PathBuf> {
    let ext = tgx_archive::FILE_EXT;
    let path = parent.join(name).join(format!("{name}.{ext}"));
    let flat = parent.join(format!("{name}.{ext}"));
    if flat.is_file() && !path.exists() {
        std::fs::create_dir_all(parent.join(name))?;
        for suffix in ["", "-wal", "-shm"] {
            let from = PathBuf::from(format!("{}{suffix}", flat.display()));
            if from.exists() {
                std::fs::rename(&from, format!("{}{suffix}", path.display()))?;
            }
        }
    }
    Ok(path)
}

/// How many of each kind a report names before it says "and N more". A sync
/// that finds a thousand reactions moved must not flush the transcript the
/// INCOMPLETE warning has to survive in.
const REPORT_CAP: usize = 20;

/// The lines a sync writes about what it found deleted and changed.
///
/// "Changed" is any difference the merge kept a version of: an edit, and also
/// a reaction or a view count moving — the line says so rather than calling
/// every one an edit.
fn change_report(deleted: &[(i64, String)], changed: &[(i64, String)]) -> Vec<String> {
    fn list(items: &[(i64, String)]) -> String {
        let mut shown: Vec<String> = items
            .iter()
            .take(REPORT_CAP)
            .map(|(id, date)| {
                if date.is_empty() {
                    format!("#{id}")
                } else {
                    format!("#{id} ({})", date.replace('T', " "))
                }
            })
            .collect();
        if items.len() > REPORT_CAP {
            shown.push(format!("and {} more", items.len() - REPORT_CAP));
        }
        shown.join(", ")
    }
    let mut out = Vec::new();
    if !deleted.is_empty() {
        out.push(format!(
            "  deleted on Telegram since the last sync, kept here: {}",
            list(deleted)
        ));
    }
    if !changed.is_empty() {
        out.push(format!(
            "  changed since the last sync (an edit, or reactions or counts moving), \
             earlier version kept: {}",
            list(changed)
        ));
    }
    out
}

pub(crate) use tgx_archive::database_files;
/// Which chats have a database in a folder. Moved into `tgx-archive` so the
/// Viewer, which links no Telegram client, can ask it too; re-exported here
/// because every caller in the exporter names it from the engine.
pub use tgx_archive::{archived_chats, Archived};

/// **The chats that already have a Classic export folder in `dir`.**
///
/// Read from the `"id"` in each folder's `result.json` — or, for a forum split
/// into topics, the first topic folder's — because the folder is named after a
/// title that may since have changed and gets `(2)` on a clash. Only the head
/// of the file is read: the id is in the header, ahead of `"messages"`, and the
/// file behind it can be hundreds of megabytes.
///
/// A folder without one — HTML only, or something that is not an export — is
/// not counted, which is the honest answer: nothing in it says whose it is.
///
/// Every folder a chat has, not the first: a re-run beside an older one is a
/// `(2)`, and both take up the space the list reports.
pub fn exported_folders(
    dir: &Path,
) -> std::io::Result<std::collections::HashMap<i64, Vec<PathBuf>>> {
    let mut out: std::collections::HashMap<i64, Vec<PathBuf>> = Default::default();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        let direct = path.join("result.json");
        let found = if direct.is_file() {
            Some(direct)
        } else {
            std::fs::read_dir(&path).ok().and_then(|inner| {
                inner
                    .filter_map(Result::ok)
                    .map(|e| e.path().join("result.json"))
                    .find(|p| p.is_file())
            })
        };
        if let Some(id) = found.as_deref().and_then(chat_id_of) {
            out.entry(id).or_default().push(path);
        }
    }
    Ok(out)
}

/// The bytes under `path`, every level down. A file counts as itself.
///
/// Unreadable entries count as nothing rather than failing the total: this is
/// a figure for a list column, and one locked file must not blank it.
pub fn disk_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| disk_size(&e.path()))
                .sum()
        })
        .unwrap_or(0)
}

/// The chat id in a `result.json`'s header.
///
/// Desktop's one-space indent is what makes this a line scan: a top-level key
/// is a line opening with exactly one space and a quote, so the `"id"` of a
/// nested object — an invite link's creator, say — is never mistaken for it.
fn chat_id_of(path: &Path) -> Option<i64> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    let head = String::from_utf8_lossy(&head);
    for line in head.lines() {
        if line.starts_with(" \"messages\"") {
            break;
        }
        if let Some(rest) = line.strip_prefix(" \"id\": ") {
            return rest.trim_end_matches(',').trim().parse().ok();
        }
    }
    None
}

/// Reserve a folder by creating it, suffixing `(2)`, `(3)`… on a clash.
///
/// **The exclusive create *is* the reservation.** Two chats whose sanitised
/// titles collide would otherwise both pick the same not-yet-existing folder
/// when `chat_concurrency > 1` and overwrite each other. This is also why a
/// leftover empty folder is skipped rather than reused — `Name (2)` after a
/// cancelled run is the deliberate trade.
pub fn unique_dir(parent: &Path, name: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(parent)?;
    let base = tgx_media::topics::sanitize_component(name, "chat");
    for i in 1..10_000 {
        let candidate = if i == 1 {
            parent.join(&base)
        } else {
            parent.join(format!("{base} ({i})"))
        };
        // create_dir errors if it already exists — that error *is* the lock.
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "too many folders with that name",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same minimal fixture `convert`'s tests use; its module is private.
    fn blank_message() -> tl::types::Message {
        tl::types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: false,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id: 1,
            from_id: None,
            from_boosts_applied: None,
            from_rank: None,
            peer_id: tl::enums::Peer::User(tl::types::PeerUser { user_id: 1 }),
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            guestchat_via_from: None,
            reply_to: None,
            date: 1_766_071_072,
            message: String::new(),
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        }
    }

    /// A message forwarded from `from_id`, optionally carrying a `from_name`.
    fn forwarded(from_id: Option<tl::enums::Peer>, from_name: Option<&str>) -> tl::types::Message {
        let fwd = tl::types::MessageFwdHeader {
            imported: false,
            saved_out: false,
            from_id,
            from_name: from_name.map(str::to_string),
            date: 0,
            channel_post: None,
            post_author: None,
            saved_from_peer: None,
            saved_from_msg_id: None,
            saved_from_id: None,
            saved_from_name: None,
            saved_date: None,
            psa_type: None,
        };
        let mut m = blank_message();
        m.fwd_from = Some(tl::enums::MessageFwdHeader::Header(fwd));
        m
    }

    fn user_peer(id: i64) -> tl::enums::Peer {
        tl::enums::Peer::User(tl::types::PeerUser { user_id: id })
    }

    #[test]
    fn a_forward_origin_nobody_named_is_worth_one_request() {
        // 94 `forwarded_from` fields came out empty in the last live run, across
        // 13 people, every one with a correct id and every one named in
        // Desktop's export. `learn_peers` reaches only a message's sender and
        // its chat — and someone you forward *from* need never have posted in
        // the chat you are exporting.
        let names = NameBook::default();
        let m = forwarded(Some(user_peer(42)), None);
        assert!(unnamed_forward_origin(&m, &names).is_some());
    }

    #[test]
    fn a_forward_telegram_already_named_costs_nothing() {
        // Telegram sends `from_name` when the source is a peer we may not know,
        // and `convert.rs` prefers it over an empty lookup — so there is nothing
        // to recover and no reason to spend a request.
        let names = NameBook::default();
        let m = forwarded(Some(user_peer(42)), Some("Ivana"));
        assert!(unnamed_forward_origin(&m, &names).is_none());
        // An empty `from_name` is not a name.
        let m = forwarded(Some(user_peer(42)), Some(""));
        assert!(unnamed_forward_origin(&m, &names).is_some());
    }

    #[test]
    fn a_forward_origin_already_in_the_book_costs_nothing() {
        let mut names = NameBook::default();
        // Written straight into the book rather than through `learn`: what is
        // under test is the lookup, not how the name got there.
        names.names.insert(
            crate::convert::peer_key(&user_peer(42)).to_string(),
            "Nađa".into(),
        );
        let m = forwarded(Some(user_peer(42)), None);
        assert!(unnamed_forward_origin(&m, &names).is_none());
    }

    #[test]
    fn a_message_that_is_not_a_forward_is_left_alone() {
        let names = NameBook::default();
        assert!(unnamed_forward_origin(&blank_message(), &names).is_none());
        // A hidden forward has a name and no peer; there is no id to resolve.
        let m = forwarded(None, Some("Someone"));
        assert!(unnamed_forward_origin(&m, &names).is_none());
    }

    #[test]
    fn a_peer_id_out_of_range_is_none_rather_than_a_panic() {
        // The checked constructors, deliberately: the `_unchecked` twins
        // `debug_assert!`, which is a panic in a debug build, on a value that
        // arrives off the wire. An out-of-range id simply goes unresolved.
        assert!(session_peer_id(&user_peer(42)).is_some());
        assert!(session_peer_id(&user_peer(-1)).is_none());
        assert!(session_peer_id(&user_peer(0)).is_none());
        assert!(
            session_peer_id(&tl::enums::Peer::Channel(tl::types::PeerChannel {
                channel_id: 3_586_682_625,
            }))
            .is_some()
        );
    }

    #[test]
    fn a_short_export_does_not_read_as_a_complete_one() {
        let mut r = ExportResult {
            expected: 6643,
            messages: 5608,
            ..Default::default()
        };
        assert!(!r.complete());
        r.messages = 6643;
        assert!(r.complete());
    }

    /// A month of a chat is not an INCOMPLETE chat — but a ranged run that was
    /// stopped or stalled before reaching the range's end still is.
    #[test]
    fn a_date_ranged_export_is_judged_by_the_walk_like_a_window() {
        let mut r = ExportResult {
            expected: 6643,
            messages: 212,
            ranged: true,
            reached_end: true,
            ..Default::default()
        };
        assert!(r.complete());
        r.reached_end = false;
        assert!(!r.complete());
    }

    #[test]
    fn a_chat_with_no_known_total_is_reported_complete() {
        let r = ExportResult {
            expected: 0,
            messages: 12,
            ..Default::default()
        };
        assert!(r.complete());
    }

    /// The trap the database output walks straight into.
    ///
    /// `reached_end` is true for essentially every successful export — `Ok(None)`
    /// is the ordinary way the read loop finishes — so writing `complete()` as
    /// `reached_end || <the count rule>` would report the 5,608-of-6,643 run
    /// above as complete and take the INCOMPLETE warning out of the product
    /// without failing a single test. The two rules are alternatives.
    #[test]
    fn reaching_the_end_does_not_excuse_a_short_folder_export() {
        let r = ExportResult {
            expected: 6643,
            messages: 5608,
            reached_end: true,
            windowed: false,
            ..Default::default()
        };
        assert!(
            !r.complete(),
            "a folder export short of Telegram's own count is INCOMPLETE, \
             whether or not the walk ended tidily"
        );
    }

    #[test]
    fn a_windowed_sync_is_judged_by_the_walk_and_not_by_the_count() {
        // It read the newest 500 of 6,643 on purpose. Measured against the
        // chat's size that is an 8% export; measured against what it set out to
        // do it is a complete one.
        let mut r = ExportResult {
            expected: 6643,
            messages: 500,
            windowed: true,
            reached_end: true,
            ..Default::default()
        };
        assert!(r.complete());
        // But a sync that was cancelled or stalled is still short.
        r.reached_end = false;
        assert!(!r.complete());
    }

    #[test]
    fn only_a_database_run_reads_a_window() {
        // Database mode with a whole chat archived: the whole point.
        assert!(reads_a_window(true, false, true));
        // Classic re-reads the chat from the beginning every time — it is
        // producing a complete standalone folder.
        assert!(!reads_a_window(false, false, true));
        // Nothing archived yet, or a first sync that was interrupted: the
        // files of what it did read were never fetched.
        assert!(!reads_a_window(true, false, false));
        // "Re-read the whole history" overrides the window.
        assert!(!reads_a_window(true, true, true));
    }

    #[test]
    fn a_read_resumes_on_what_can_pass_and_ends_on_what_cannot() {
        let wait = std::time::Duration::from_secs(7);
        assert_eq!(resume_after(&EnrichError::Transient(wait)), Some(wait));
        for passing in [
            EnrichError::Unavailable("RPC_CALL_FAIL".into()),
            EnrichError::Offline("read 0 bytes".into()),
        ] {
            assert_eq!(resume_after(&passing), Some(UNAVAILABLE_PAUSE));
        }
        for final_ in [
            EnrichError::Refused("CHANNEL_PRIVATE".into()),
            EnrichError::Failed("bad response".into()),
        ] {
            assert_eq!(resume_after(&final_), None);
        }
    }

    #[test]
    fn a_file_missing_from_the_archive_is_fetched_however_old_its_message_is() {
        // The question is whether the *archive* has the bytes, never whether
        // the message is new. Gating on "the message was just inserted" means a
        // file skipped the first time — media off, over the size limit, a
        // download that failed — is skipped for good.
        assert!(worth_fetching(77, false, false));

        // Already stored by an earlier run: nothing to do.
        assert!(!worth_fetching(77, false, true));
        // Already promised by an earlier message in *this* run. `has_blob`
        // cannot see this — nothing reaches `blobs` until the pool has run — so
        // without the queue set the file would be fetched twice.
        assert!(!worth_fetching(77, true, false));
        // A stripped thumbnail has no Telegram file id and is never archived.
        assert!(!worth_fetching(0, false, false));
    }

    #[tokio::test]
    async fn every_message_carrying_a_file_is_linked_and_one_job_fetches_it() {
        let path = std::env::temp_dir().join(format!("tgx-links-{}.sqlite", std::process::id()));
        for s in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{s}", path.display()));
        }
        let store = tgx_archive::Store::open(&path).await.unwrap();
        let job = |message_id: i64, file_id: i64| PendingDownload {
            job: plan::DownloadJob {
                dest: "photos/photo_1.jpg".into(),
                thumb_dest: None,
                preview_dest: None,
                size: 2,
                inline_bytes: None,
                message_id,
                file_id,
                kind: "photos",
                mime_type: "image/jpeg".into(),
                role: "photo",
                already_saved: false,
            },
            media: None,
        };
        let mut queued = HashSet::new();
        let mut jobs = Vec::new();
        // Sent, then sent again in the same run; and a blur with no file id.
        for (message, file) in [(1, 77), (2, 77), (3, 0)] {
            let fresh = vec![job(message, file)];
            jobs.extend(
                link_and_filter(&store, 7, fresh, &mut queued)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(jobs.len(), 1, "one download");
        assert_eq!(
            store.media_of(7, 2).await.unwrap()[0].size,
            None,
            "nothing has arrived yet, and the link says so"
        );
        store
            .put_blob(77, "photos", "image/jpeg", None, b"px", 1)
            .await
            .unwrap();
        // Sent once more in a later sync, its bytes long stored.
        let mut queued = HashSet::new();
        let later = link_and_filter(&store, 7, vec![job(9, 77)], &mut queued).await;
        assert!(later.unwrap().is_empty());
        for message in [1, 2, 9] {
            let files = store.media_of(7, message).await.unwrap();
            assert_eq!(files.len(), 1, "message {message}");
            assert_eq!((files[0].file_id, files[0].size), (77, Some(2)));
        }
        assert!(store.media_of(7, 3).await.unwrap().is_empty());
    }

    /// How many `Progress::Messages` a chat of `total` messages would send.
    fn reports_for(total: i64) -> usize {
        let stride = progress_stride(total);
        (1..=total as usize)
            .filter(|d| d.is_multiple_of(stride))
            .count()
    }

    #[test]
    fn a_short_chat_reports_more_than_its_final_count() {
        // The defect: at a flat every-hundredth, a 60-message chat sent nothing
        // during the read and its row sat at 0 until the export finished.
        assert_eq!(progress_stride(60), 10);
        assert_eq!(reports_for(60), 6);
    }

    #[test]
    fn a_long_chat_reports_once_per_percent_and_not_once_per_message() {
        assert_eq!(progress_stride(6643), 66);
        assert_eq!(reports_for(6643), 100);
    }

    #[test]
    fn an_uncounted_chat_still_advances_its_counter() {
        // `0` here is "we never got a count", so there is no bar to fill; the
        // floor is the whole rule and the counter still moves.
        assert_eq!(progress_stride(0), 10);
    }

    #[test]
    fn unique_dir_reserves_by_creating() {
        let parent = std::env::temp_dir().join(format!("tgx-uniq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let a = unique_dir(&parent, "Dev Team").unwrap();
        let b = unique_dir(&parent, "Dev Team").unwrap();
        assert_ne!(a, b);
        assert!(a.ends_with("Dev Team"));
        assert!(b.ends_with("Dev Team (2)"));
        // Both exist: the create is the lock, so a concurrent caller cannot
        // pick the same not-yet-existing path.
        assert!(a.is_dir() && b.is_dir());
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn unique_dir_sanitises_the_title() {
        let parent = std::env::temp_dir().join(format!("tgx-uniq2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let d = unique_dir(&parent, "a/b:c").unwrap();
        assert!(d.ends_with("a_b_c"), "got {d:?}");
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn the_change_report_names_ids_and_dates_and_caps_the_list() {
        let deleted = vec![(5, "2026-04-18T19:01:59".to_string())];
        let changed: Vec<(i64, String)> = (1..=25).map(|i| (i, String::new())).collect();
        let lines = change_report(&deleted, &changed);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].ends_with("#5 (2026-04-18 19:01:59)"),
            "{}",
            lines[0]
        );
        assert!(lines[1].ends_with("#20, and 5 more"), "{}", lines[1]);
        assert!(change_report(&[], &[]).is_empty());
    }

    #[tokio::test]
    async fn a_run_reports_exactly_what_it_marked_and_versioned() {
        let path = std::env::temp_dir().join(format!("tgx-changes-{}.sqlite", std::process::id()));
        for s in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{s}", path.display()));
        }
        let store = tgx_archive::Store::open(&path).await.unwrap();
        let msg = |id: i64, text: &str| {
            serde_json::json!({"id": id, "type": "message", "date": "2026-01-01T10:00:00", "text": text})
                .as_object()
                .unwrap()
                .clone()
        };
        for id in [1, 2, 3] {
            store.merge(7, id, None, &msg(id, "a"), 100).await.unwrap();
        }
        // The next run: 2 is edited, 3 is gone.
        store.merge(7, 1, None, &msg(1, "a"), 200).await.unwrap();
        store.merge(7, 2, None, &msg(2, "b"), 200).await.unwrap();
        store
            .mark_unseen_deleted(7, 0, &[1, 2].into(), 200)
            .await
            .unwrap();
        let (deleted, changed) = store.changes_at(7, 200).await.unwrap();
        assert_eq!(deleted, vec![(3, "2026-01-01T10:00:00".to_string())]);
        assert_eq!(changed.iter().map(|c| c.0).collect::<Vec<_>>(), vec![2]);
        // And the first run's own timestamp reports nothing of this one's.
        let (d, c) = store.changes_at(7, 100).await.unwrap();
        assert!(d.is_empty() && c.is_empty());
    }

    #[test]
    fn a_database_lives_in_a_folder_of_its_own() {
        let parent = std::env::temp_dir().join(format!("tgx-arch1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let p = archive_path(&parent, "Dev Team").unwrap();
        assert_eq!(p, parent.join("Dev Team").join("Dev Team.sqlite"));
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn the_chats_with_a_database_are_read_from_inside_the_files() {
        let parent = std::env::temp_dir().join(format!("tgx-arch3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        // A foldered database, named after a title Telegram has since changed.
        let s = tgx_archive::Store::open(&archive_path(&parent, "Old Name").unwrap())
            .await
            .unwrap();
        s.upsert_chat(7, "New Name", "private_group", 1)
            .await
            .unwrap();
        drop(s);
        // A flat one from an earlier build.
        let s = tgx_archive::Store::open(&parent.join("Mum.sqlite"))
            .await
            .unwrap();
        s.upsert_chat(8, "Mum", "personal_chat", 1).await.unwrap();
        drop(s);
        // And a .sqlite that is not ours.
        std::fs::write(parent.join("notes.sqlite"), b"not a database").unwrap();
        // And the old one-file-for-the-account database, holding two chats.
        let s = tgx_archive::Store::open(&parent.join("telegram.sqlite"))
            .await
            .unwrap();
        s.upsert_chat(7, "New Name", "private_group", 1)
            .await
            .unwrap();
        s.upsert_chat(9, "Telegram", "personal_chat", 1)
            .await
            .unwrap();
        drop(s);

        let found = archived_chats(&parent).await.unwrap();
        let mut ids: Vec<i64> = found.chats.iter().map(|(id, _)| *id).collect();
        ids.sort();
        assert_eq!(ids, vec![7, 8]);
        let mut skipped: Vec<_> = found.unreadable.iter().map(|(p, _)| p.clone()).collect();
        skipped.sort();
        assert_eq!(
            skipped,
            vec![parent.join("notes.sqlite"), parent.join("telegram.sqlite")]
        );
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn a_chat_with_a_file_per_old_name_syncs_into_the_newest() {
        let parent = std::env::temp_dir().join(format!("tgx-arch5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        // One group, renamed twice, a database per name. "A first" sorts
        // first and was synced longest ago; "C third" never finished a walk.
        for (name, synced) in [
            ("A first", Some(10)),
            ("B second", Some(30)),
            ("C third", None),
        ] {
            let s = tgx_archive::Store::open(&archive_path(&parent, name).unwrap())
                .await
                .unwrap();
            s.upsert_chat(7, name, "private_supergroup", 1)
                .await
                .unwrap();
            if let Some(at) = synced {
                let run = s.start_run(7, "database", None, "{}", at).await.unwrap();
                s.finish_run(run, 0, 0, 0, 0, true, at).await.unwrap();
            }
            drop(s);
        }

        let found = archived_chats(&parent).await.unwrap();
        assert_eq!(found.chats, vec![(7, "B second".to_string())]);
        assert_eq!(
            found.files[&7],
            parent.join("B second").join("B second.sqlite")
        );
        assert_eq!(found.synced[&7], 30);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn a_classic_folder_is_known_by_the_id_in_its_result_json() {
        let parent = std::env::temp_dir().join(format!("tgx-arch4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        // A whole-chat export, with a nested "id" ahead of the chat's own.
        let one = parent.join("Dev Team");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::write(
            one.join("result.json"),
            "{\n \"name\": \"Dev Team\",\n \"invite\": {\n  \"id\": 5\n },\n \"id\": 7,\n \"messages\": []\n}",
        )
        .unwrap();
        // A forum split into topics: the id is one level down.
        let forum = parent.join("Forum").join("General");
        std::fs::create_dir_all(&forum).unwrap();
        std::fs::write(
            forum.join("result.json"),
            "{\n \"name\": \"Forum\",\n \"type\": \"public_supergroup\",\n \"id\": 8,\n \"messages\": []\n}",
        )
        .unwrap();
        // HTML only: nothing says whose it is.
        std::fs::create_dir_all(parent.join("Pages")).unwrap();
        std::fs::write(parent.join("Pages").join("messages.html"), "<html>").unwrap();

        let found = exported_folders(&parent).unwrap();
        assert_eq!(
            found[&8],
            vec![parent.join("Forum")],
            "the chat's folder, not the topic's"
        );
        let mut ids: Vec<i64> = found.into_keys().collect();
        ids.sort();
        assert_eq!(ids, vec![7, 8]);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn a_flat_database_from_an_earlier_build_moves_into_its_folder() {
        let parent = std::env::temp_dir().join(format!("tgx-arch2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join("Dev Team.sqlite"), b"db").unwrap();
        std::fs::write(parent.join("Dev Team.sqlite-wal"), b"wal").unwrap();
        let p = archive_path(&parent, "Dev Team").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"db");
        assert_eq!(
            std::fs::read(format!("{}-wal", p.display())).unwrap(),
            b"wal",
            "the WAL goes with the file it belongs to"
        );
        assert!(!parent.join("Dev Team.sqlite").exists());
        assert!(!parent.join("Dev Team.sqlite-wal").exists());

        // A folder that already holds a database is never overwritten.
        std::fs::write(parent.join("Dev Team.sqlite"), b"stray").unwrap();
        archive_path(&parent, "Dev Team").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"db");
        let _ = std::fs::remove_dir_all(&parent);
    }

    fn listed(id: i64, title: &str) -> ChatInfo {
        ChatInfo {
            id,
            title: title.into(),
            kind: crate::client::ChatKind::Supergroup,
            last_activity: 0,
            is_forum: false,
            public: false,
            message_count: None,
            migration: None,
        }
    }

    #[tokio::test]
    async fn two_chats_with_one_name_get_a_database_each() {
        let parent = std::env::temp_dir().join(format!("tgx-clash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        // The first chat takes the plain name and records itself in it.
        let (first, path) = open_archive(&parent, None, &listed(5, "Admini"))
            .await
            .unwrap();
        assert_eq!(path, parent.join("Admini").join("Admini.sqlite"));
        first
            .upsert_chat(5, "Admini", "private_group", 1)
            .await
            .unwrap();
        drop(first);
        // It finds the same file on the next run.
        let (_, again) = open_archive(&parent, None, &listed(5, "Admini"))
            .await
            .unwrap();
        assert_eq!(again, path);
        // A second chat that sanitises to the same name is kept apart, by id —
        // and on every later run, because the plain name still holds the first.
        for _ in 0..2 {
            let (_, other) = open_archive(&parent, None, &listed(9, "Admini"))
                .await
                .unwrap();
            assert_eq!(
                other,
                parent.join("Admini (9)").join("Admini (9).sqlite"),
                "one database per chat"
            );
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn a_database_the_caller_found_must_hold_this_chat() {
        let parent = std::env::temp_dir().join(format!("tgx-found-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let path = archive_path(&parent, "Mum").unwrap();
        let store = tgx_archive::Store::open(&path).await.unwrap();
        store
            .upsert_chat(8, "Mum", "personal_chat", 1)
            .await
            .unwrap();
        drop(store);
        let (_, kept) = open_archive(&parent, Some(&path), &listed(8, "Renamed"))
            .await
            .unwrap();
        assert_eq!(kept, path, "found by what is inside it, not by the title");
        let other = open_archive(&parent, Some(&path), &listed(9, "Mum")).await;
        assert!(matches!(other, Err(ExportError::Settings(_))));
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn the_scratch_tree_goes_however_the_run_ends() {
        let parent = std::env::temp_dir().join(format!("tgx-scratch-{}", std::process::id()));
        let tree = parent.join(".tgx-scratch").join("7");
        std::fs::create_dir_all(tree.join("0").join("photos")).unwrap();
        std::fs::write(tree.join("0").join("photos").join("photo_1.jpg"), b"x").unwrap();
        // An early return, a `?` or a cancel: all of them drop the guard.
        let leave = |guard: ScratchTree| -> Result<(), ExportError> {
            let _guard = guard;
            Err(ExportError::Cancelled)
        };
        assert!(leave(ScratchTree(tree.clone())).is_err());
        assert!(!tree.exists(), "somebody's photos left in Exports/");
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_sleeps_in_slices_not_one_block() {
        // With a paused clock, a flat sleep and a sliced one both return
        // instantly; what this pins is that the total is right and the
        // function yields repeatedly rather than once.
        let start = tokio::time::Instant::now();
        sleep_in_slices_until(std::time::Duration::from_secs(120), &Cancel::new()).await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(120));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_token_stops_a_long_wait() {
        // The defect this prevents: Stop clicked during a two-minute rate limit
        // used to do nothing until the wait ran out. One slice is the ceiling.
        let signal = Cancel::new();
        signal.cancel();
        let start = tokio::time::Instant::now();
        sleep_in_slices_until(std::time::Duration::from_secs(120), &signal).await;
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "waited {:?} of a cancelled 120s sleep",
            start.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_uncancelled_wait_still_runs_its_full_length() {
        let signal = Cancel::new();
        let start = tokio::time::Instant::now();
        sleep_in_slices_until(std::time::Duration::from_secs(120), &signal).await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(120));
        assert!(!signal.is_cancelled());
    }

    #[test]
    fn a_fresh_signal_is_not_cancelled_and_reset_clears_one_that_is() {
        let signal = Cancel::new();
        assert!(!signal.is_cancelled());
        signal.cancel();
        assert!(signal.is_cancelled());
        signal.reset();
        assert!(!signal.is_cancelled());
    }

    #[test]
    fn a_detail_line_never_carries_the_message_text() {
        // `tgx.log` sits beside the executable and an export is other people's
        // conversation. The line reports the text's *length* so an empty
        // message can be told from a lost one, and never the text.
        let secret = "meet me at the usual place";
        let m = serde_json::json!({
            "id": 104,
            "type": "message",
            "from": "Nada",
            "text": secret,
            "media_type": "sticker",
            "file": "stickers/sticker.webp",
        });
        let line = describe(m.as_object().unwrap(), "ćaskanje", 1, None);
        assert!(
            !line.contains(secret),
            "the text leaked into the log: {line}"
        );
        assert!(line.contains("#104"));
        assert!(line.contains("[ćaskanje]"));
        assert!(line.contains("Nada"));
        assert!(line.contains("sticker"));
        assert!(line.contains("stickers/sticker.webp"));
        assert!(line.contains("text:26"), "the length is the point: {line}");
        assert!(line.contains("+1 download"));
        assert_eq!(line.lines().count(), 1, "one message, one line");
    }

    #[test]
    fn a_segmented_text_is_counted_not_quoted() {
        // A formatted message arrives as an array of segments, and one of them
        // is the text. Counting the array is what keeps it out of the log.
        let m = serde_json::json!({
            "id": 1,
            "type": "message",
            "actor": "UA KOLAB",
            "text": ["private words ", {"type": "mention", "text": "@someone"}],
        });
        let line = describe(m.as_object().unwrap(), "t", 0, None);
        assert!(!line.contains("private words"));
        assert!(!line.contains("@someone"));
        assert!(line.contains("text:2"));
        // Falls back to the actor when there is no `from`.
        assert!(line.contains("UA KOLAB"));
    }

    #[test]
    fn a_skipped_file_is_named_as_skipped_rather_than_quoted() {
        let m = serde_json::json!({
            "id": 7,
            "type": "message",
            "text": "",
            "file": crate::plan::TOO_LARGE,
        });
        let line = describe(m.as_object().unwrap(), "t", 0, None);
        assert!(line.contains("file=skipped"), "{line}");
        assert!(!line.contains("exceeds maximum size"), "{line}");
    }

    #[test]
    fn bytes_are_reported_at_a_scale_a_reader_can_use() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 kB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
    }
}
