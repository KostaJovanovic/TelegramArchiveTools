//! `TelegramTools summarise`: what happened in a chat between two dates, in a
//! local model's words.
//!
//! This half reads the chat — a database or a folder export, through the same
//! reader as the report — picks the range's messages by **wall clock**
//! (`Msg::when`: a day is the day on the calendar), maps them to digest rows,
//! and hands them to `tga-sum`, which does the cutting, the prompting and the
//! talking to the model. The summary is written beside the export, in
//! `analysis\summaries\`, and printed as it is written.
//!
//! **stdout is the summary; stderr is the narration.** The narration names
//! counts and timings and never a message, the rule `tga-sum` holds for its
//! own events.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use tga_sum::ocr::{Photo, Readings};
use tga_sum::speech::Heard;
use tga_sum::{
    Cache, Client, Event, Grounding, Keeper, Lang, Launch, Length, Request, Summary, Turn, Want,
};

use crate::cli::{digest_row, thousands, Stored};

pub const USAGE: &str = "\
TelegramTools summarise -- a local model's summary of a date range

    TelegramTools summarise <database or export folder> --from <day> [options]

    `summarize` and `summary` are the same command. Needs a llama-server
    already running on this machine with the model loaded (the window's
    Summaries view starts one); nothing leaves 127.0.0.1 unless --links.

Options
    --from YYYY-MM-DD   the first day, inclusive
    --to YYYY-MM-DD     the last day, inclusive (default: the --from day)
    --last-24h          instead of the days: the 24 hours before the chat's
                        last message, as Catch up's \"24 h\" reads them
    --short             one paragraph (the default)
    --detailed          paragraphs by theme, citing message ids as [#id]
    --sections          headed bullet points: key events, decisions, plans,
                        disagreements, open questions; cited
    --brief             a catch-up: one bold line, then a few cited bullets
    --by-topic          a forum: one summary per topic, busiest first, with an
                        overview above them when --detailed or --sections
    --topic NAME        a forum: that one topic only
    --lang sr|en|chat   Serbian (Latin, ekavian), English, or whatever the chat
                        is mostly written in. Default: sr
    --chat ID|TITLE     which chat, in a database holding more than one
    --port N            the model server's port on 127.0.0.1 (default 8080)
    --out PATH          where to write it (default: beside the export, in
                        analysis\\summaries\\)
    --no-cache          ask the model again for every part
    --links             read the web pages the messages linked, and put what
                        they say beside the message. Goes out to the
                        internet, politely; each page is fetched once and kept
                        in analysis\\summaries\\cache\\links.json
    --any-model         use whatever model the server has loaded, not only
                        a Gemma; the prompts and sampling are tuned for Gemma
    --input PATH        ask no model: write the prompt and the messages a
                        summary read in one call would send, to put the same
                        input to another model. It holds the messages' text.
";

/// A chat read for summarising: the export, and what turns its messages into
/// rows.
pub struct Chat {
    pub export: tga_read::Export,
    people: tga_metrics::People,
    stored: Option<Stored>,
    /// The folder the export's own outputs go in: the database's folder, or
    /// the export folder.
    pub home: PathBuf,
    /// The chat's id, as its database has it.
    chat_id: Option<i64>,
    /// Its database is not the only one in `home`, so what is written there
    /// carries the chat's id ([`Chat::summary_path`]).
    shared: bool,
    /// The chat's words ([`WORDS`]), for the model.
    pub words: Vec<tga_sum::Word>,
}

/// The words a summary hands the model: `TERM = what it means`, one per
/// line. In the chat's folder for that chat alone, and in the folder above
/// (the export folder, beside `people.json`) for every chat in it; both are
/// read, the chat's own first.
pub const WORDS: &str = "words.txt";

/// The words in `home` and the folder above it. A file that is missing or
/// will not read is no words, never an error: the list only helps.
pub fn words_for(home: &Path) -> Vec<tga_sum::Word> {
    [Some(home), home.parent()]
        .into_iter()
        .flatten()
        .filter_map(|d| std::fs::read_to_string(d.join(WORDS)).ok())
        .flat_map(|t| tga_sum::words::parse(&t))
        .collect()
}

/// ReVision's data folder, when the models folder is its `models` (the
/// summaries share it): where its open projects keep their words.
pub fn revision_beside(models: &Path) -> Option<PathBuf> {
    let data = models.parent()?;
    data.join("open").is_dir().then(|| data.to_path_buf())
}

/// The words ReVision's projects hold for a group titled `title`: one
/// glossary for both programs (the account holder's ask, 2026-11-27).
/// ReVision names a group by its chat's title, in each open project's
/// `groups.json`, and keeps its words in `project\edits.json`. Read only;
/// anything missing or unreadable is no words.
pub fn revision_words(data: &Path, title: &str) -> Vec<tga_sum::Word> {
    revision_projects(data, title)
        .iter()
        .flat_map(|p| revision_glossary(p))
        .collect()
}

fn read_json(p: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// ReVision's open projects whose `groups.json` names a group titled `title`.
fn revision_projects(data: &Path, title: &str) -> Vec<PathBuf> {
    let mut projects: Vec<PathBuf> = std::fs::read_dir(data.join("open"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|project| {
            read_json(&project.join("groups.json"))
                .and_then(|g| g.get("groups")?.as_array().cloned())
                .is_some_and(|g| {
                    g.iter()
                        .any(|t| t.as_str().map(str::trim) == Some(title.trim()))
                })
        })
        .collect();
    projects.sort();
    projects
}

/// A ReVision project's words, by term.
fn revision_glossary(project: &Path) -> Vec<tga_sum::Word> {
    let Some(words) = read_json(&project.join("project").join("edits.json"))
        .and_then(|e| e.get("words")?.as_object().cloned())
    else {
        return Vec::new();
    };
    let mut words: Vec<tga_sum::Word> = words.values().filter_map(revision_word).collect();
    words.sort_by_key(|w| w.term.to_lowercase());
    words
}

/// One of ReVision's words as a line for the model: `full: def`, as its
/// `facts_lines` writes it; a sender's name says it is one.
fn revision_word(w: &serde_json::Value) -> Option<tga_sum::Word> {
    let field = |k: &str| w.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
    let (term, full, def) = (field("term"), field("full"), field("def"));
    let means = match (full.is_empty(), def.is_empty() || def == full) {
        (true, true) => return None,
        (false, true) => full.to_string(),
        (true, false) => def.to_string(),
        (false, false) => format!("{full}: {def}"),
    };
    let means = if field("kind") == "name" {
        format!("the sender {term}, who is {means}")
    } else {
        means
    };
    (!term.is_empty()).then(|| tga_sum::Word {
        term: term.to_string(),
        means,
    })
}

impl Chat {
    /// The chat's own words, then ReVision's for it when `revision` is its
    /// data folder ([`revision_beside`]).
    /// Then the organisations' short names (ReVision's `{{facts}}` has them
    /// too), from People's list beside the export and ReVision's project, after
    /// every glossary so a glossary's meaning of a word wins.
    pub fn words_with(&self, revision: Option<&Path>) -> Vec<tga_sum::Word> {
        let mut words = self.words.clone();
        let projects = revision
            .map(|data| revision_projects(data, self.title()))
            .unwrap_or_default();
        for project in &projects {
            words.extend(revision_glossary(project));
        }
        if let Some(export) = self.home.parent() {
            words.extend(crate::people::org_words(export));
        }
        for project in &projects {
            words.extend(crate::people::org_words(&project.join("project")));
        }
        words
    }

    /// Read a database (the file, or a folder holding one) or a folder export.
    pub fn open(path: &Path, chat: Option<&str>) -> Result<Chat> {
        let database = tga_db::find(path);
        if database.is_none() && !path.is_dir() {
            bail!("Not a database or an export folder: {}", path.display());
        }
        let export = match &database {
            Some(db) => tga_db::load(db, chat, None)?,
            None => tga_read::load(path, None)?,
        };
        if export.msgs.is_empty() {
            bail!("That export has no messages in it.");
        }
        let people = tga_metrics::People::new(&export);
        let stored = database.as_deref().and_then(|db| Stored::open(db, &export));
        let home = match &database {
            Some(db) => crate::refresh::beside(db),
            None => path.to_path_buf(),
        };
        Ok(Chat {
            chat_id: export.topics.iter().find_map(|t| t.chat_id),
            shared: database.as_deref().is_some_and(shares_its_folder),
            export,
            people,
            stored,
            words: words_for(&home),
            home,
        })
    }

    pub fn title(&self) -> &str {
        &self.export.name
    }

    /// The file a summary of `options` is saved as: [`Options::path`], and
    /// with another database in the folder, the chat's id after it — the two
    /// chats' summaries of the same days had one name.
    pub fn summary_path(&self, options: &Options) -> PathBuf {
        tagged(options.path(&self.home, &self.topics()), self.tag())
    }

    /// The chat's id, when what is written beside its database carries it.
    pub(crate) fn tag(&self) -> Option<i64> {
        self.chat_id.filter(|_| self.shared)
    }

    /// The summary of `options` already saved, under either name: a database
    /// may have been alone in its folder then and not now, or the other way
    /// round. A plain name in a shared folder may be the other chat's, which
    /// its first line says.
    pub fn saved_summary(&self, options: &Options) -> Option<PathBuf> {
        let plain = options.path(&self.home, &self.topics());
        let own = tagged(plain.clone(), self.chat_id);
        if own != plain && own.is_file() {
            return Some(own);
        }
        let ours = || {
            std::fs::read_to_string(&plain)
                .is_ok_and(|t| t.starts_with(&format!("# {} · ", self.title())))
        };
        (plain.is_file() && (!self.shared || ours())).then_some(plain)
    }

    /// A forum, split into topics. Anything else has one.
    pub fn forum(&self) -> bool {
        self.export.topics.len() > 1
    }

    pub fn topics(&self) -> Vec<String> {
        self.export.topics.iter().map(|t| t.name.clone()).collect()
    }

    /// A topic by its name, or failing that by its number from 1.
    pub fn topic(&self, wanted: &str) -> Option<usize> {
        let t = &self.export.topics;
        t.iter()
            .position(|t| t.name.eq_ignore_ascii_case(wanted))
            .or_else(|| {
                t.iter()
                    .position(|t| t.name.to_lowercase().contains(&wanted.to_lowercase()))
            })
            .or_else(|| {
                wanted
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=t.len()).contains(n))
                    .map(|n| n - 1)
            })
    }

    /// The first and last day anything was said.
    pub fn span(&self) -> Option<(NaiveDate, NaiveDate)> {
        let first = self.export.msgs.iter().map(|m| m.when.date()).min()?;
        let last = self.export.msgs.iter().map(|m| m.when.date()).max()?;
        Some((first, last))
    }

    /// The 24 hours before the newest message: what was sent after, in unix
    /// seconds, and the first and last day those hours fall on.
    ///
    /// **Before the last message, not before now**, so a chat that went quiet
    /// yesterday still has a last day to read. Hours, not days, so it reads
    /// `Msg::unix`, which a clock change does not move.
    pub fn last_hours(&self) -> Option<(i64, NaiveDate, NaiveDate)> {
        let newest = self.export.msgs.iter().map(|m| m.unix).max()?;
        self.hours_before(newest)
    }

    /// The 24 hours before `end` (unix seconds): what was sent after, and the
    /// first and last day of the messages in them; `None` when nothing was.
    pub fn hours_before(&self, end: i64) -> Option<(i64, NaiveDate, NaiveDate)> {
        let after = end - DAY_SECS;
        let days = self
            .export
            .msgs
            .iter()
            .filter(|m| m.unix > after && m.unix <= end)
            .map(|m| m.when.date());
        let (from, to) = days.fold(None, |span: Option<(NaiveDate, NaiveDate)>, d| {
            Some(span.map_or((d, d), |(a, b)| (a.min(d), b.max(d))))
        })?;
        Some((after, from, to))
    }

    /// The messages between two days, both inclusive, oldest first — of one
    /// topic, or of all. Attachments are read here, so only the range's are.
    pub fn rows(
        &self,
        from: NaiveDate,
        to: NaiveDate,
        topic: Option<usize>,
    ) -> Vec<tga_notes::Row> {
        self.rows_where(|m| (from..=to).contains(&m.when.date()), topic)
    }

    /// The messages `options` asks for: its days, and its hours when it
    /// names them.
    pub fn rows_for(&self, options: &Options) -> Vec<tga_notes::Row> {
        self.rows_where(|m| options.keeps(m), options.topic)
    }

    /// The messages `keep` says yes to, oldest first: a catch-up's days need
    /// not be one run of them.
    pub fn rows_where(
        &self,
        keep: impl Fn(&tga_read::Msg) -> bool,
        topic: Option<usize>,
    ) -> Vec<tga_notes::Row> {
        let mut picked: Vec<&tga_read::Msg> = self
            .export
            .msgs
            .iter()
            .filter(|m| keep(m))
            .filter(|m| topic.is_none_or(|t| m.topic == t))
            .collect();
        picked.sort_by_key(|m| (m.when, m.id));
        let ids: HashSet<i64> = picked.iter().map(|m| m.id).collect();
        // A reply to something older than the range is read with a line of
        // what it answers: in a catch-up's last hours that is most replies
        // that matter, and without it "who holds it?" is about nothing.
        let wanted: HashSet<i64> = picked
            .iter()
            .filter_map(|m| m.reply_to)
            .filter(|re| !ids.contains(re))
            .collect();
        let parents: HashMap<i64, &tga_read::Msg> = if wanted.is_empty() {
            HashMap::new()
        } else {
            self.export
                .msgs
                .iter()
                .filter(|m| wanted.contains(&m.id))
                .map(|m| (m.id, m))
                .collect()
        };
        picked
            .into_iter()
            .map(|m| {
                let mut row = digest_row(&self.export, m, &self.people, self.stored.as_ref());
                if let Some(p) = m.reply_to.and_then(|re| parents.get(&re)) {
                    row.re_text = self.said(p);
                }
                // A poll's row had no text at all, so a voting topic read as
                // empty lines. Here and not in `digest_row`: the digest's
                // bytes are the analyser's baseline.
                if let Some(poll) = &m.poll {
                    row.text = format!("{} {}", poll_text(poll), row.text)
                        .trim_end()
                        .to_string();
                }
                row
            })
            .collect()
    }

    /// `name: text` of a message, for the line of a reply to it.
    fn said(&self, m: &tga_read::Msg) -> String {
        let who = self.people.name_of(&self.people.key_of(m));
        let what = if m.text.trim().is_empty() {
            format!(
                "[{}]",
                if m.media.is_empty() {
                    "message"
                } else {
                    &m.media
                }
            )
        } else {
            m.text.clone()
        };
        format!("{who}: {what}")
    }

    /// The photos among `rows`: the row each is on, a name for the picture
    /// that holds across runs, and where its bytes are. A folder export's
    /// photo is a file on disk; a database's is a stored blob.
    fn pictures(&self, rows: &[tga_notes::Row]) -> Vec<(usize, String, Picture)> {
        self.files_of(rows, &["photo"])
    }

    /// The voice messages and videos among `rows`, as [`Chat::pictures`].
    fn recordings(&self, rows: &[tga_notes::Row]) -> Vec<(usize, String, Picture)> {
        self.files_of(rows, &tga_sum::speech::KINDS)
    }

    fn files_of(&self, rows: &[tga_notes::Row], kinds: &[&str]) -> Vec<(usize, String, Picture)> {
        let at: std::collections::HashMap<i64, usize> =
            rows.iter().enumerate().map(|(i, r)| (r.id, i)).collect();
        let mut out = Vec::new();
        for m in &self.export.msgs {
            let Some(&row) = at.get(&m.id) else { continue };
            if !kinds.contains(&m.media.as_str()) {
                continue;
            }
            let on_disk = (!m.file.is_empty())
                .then(|| self.export.topics.get(m.topic))
                .flatten()
                .map(|t| t.folder.join(&m.file))
                .filter(|p| p.is_file());
            if let Some(path) = on_disk {
                let size = path.metadata().map(|d| d.len()).unwrap_or(0);
                out.push((row, format!("file:{}:{size}", m.file), Picture::Disk(path)));
            } else if let Some((key, file_id, kind)) =
                self.stored.as_ref().and_then(|s| s.picture(m.id))
            {
                out.push((row, key, Picture::Stored(file_id, kind)));
            }
        }
        out.sort_by_key(|(row, ..)| *row);
        out
    }

    /// The links among `rows`: the row each is on, and the links its message
    /// carries that are ever fetched, cleaned and each once.
    fn links(&self, rows: &[tga_notes::Row]) -> Vec<(usize, Vec<tga_links::Link>)> {
        let at: std::collections::HashMap<i64, usize> =
            rows.iter().enumerate().map(|(i, r)| (r.id, i)).collect();
        let mut out = Vec::new();
        for m in &self.export.msgs {
            let Some(&row) = at.get(&m.id) else { continue };
            let mut links = tga_links::found(&m.text);
            for l in m.links.iter().filter_map(|u| tga_links::link(u)) {
                if !links.iter().any(|o| o.url == l.url) {
                    links.push(l);
                }
            }
            links.retain(|l| l.kind.fetched());
            if !links.is_empty() {
                out.push((row, links));
            }
        }
        out.sort_by_key(|(row, _)| *row);
        out
    }

    fn bytes(&self, picture: &Picture) -> Option<Vec<u8>> {
        match picture {
            Picture::Disk(path) => std::fs::read(path).ok(),
            Picture::Stored(file_id, kind) => self.stored.as_ref()?.blob(*file_id, kind),
        }
    }
}

/// Where a photo's bytes are.
enum Picture {
    Disk(PathBuf),
    Stored(i64, String),
}

/// Photos read for one OCR call's worth of progress, and saved between: a
/// stopped run keeps what it read.
const PHOTO_BATCH: usize = 40;

/// `[poll "question": a / b / c, 77 voters]`, with each answer's count when
/// the export has one (an anonymous poll's are all 0, so none are shown).
fn poll_text(poll: &tga_read::Poll) -> String {
    let counted = poll.answers.iter().any(|a| a.voters > 0);
    let answers: Vec<String> = poll
        .answers
        .iter()
        .map(|a| {
            if counted {
                format!("{} ({})", a.text, a.voters)
            } else {
                a.text.clone()
            }
        })
        .collect();
    let closed = if poll.closed { ", closed" } else { "" };
    // Without counts the line said nothing of a result, and a poll read as
    // part of the vote before it (2026-11-28, ЦМШ).
    let shown = if counted { "" } else { ", result not shown" };
    format!(
        "[poll \"{}\": {}, {} voters{closed}{shown}]",
        poll.question,
        answers.join(" / "),
        poll.total_voters
    )
}

/// The OCR model's file name, which the readings are kept under.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Fill `rows`' photo text from what was read before; the photos never read
/// are returned, with the key their reading will be kept under.
fn kept_readings(
    readings: &Readings,
    model: &str,
    rows: &mut [tga_notes::Row],
    pictures: Vec<(usize, String, Picture)>,
) -> Vec<(usize, String, Picture)> {
    let mut todo = Vec::new();
    for (row, name, picture) in pictures {
        let key = Readings::key(model, &name);
        match readings.get(&key) {
            Some(text) => rows[row].photo_text = text.to_string(),
            None => todo.push((row, key, picture)),
        }
    }
    todo
}

/// The readings file beside an export.
fn readings_at(home: &Path) -> Readings {
    Readings::at(
        &home
            .join("analysis")
            .join("summaries")
            .join("cache")
            .join("photos.json"),
    )
}

/// The linked pages kept beside an export.
fn pages_at(home: &Path) -> tga_links::Pages {
    tga_links::Pages::at(
        &home
            .join("analysis")
            .join("summaries")
            .join("cache")
            .join("links.json"),
    )
}

/// What the model reads of a card.
fn page_of(card: &tga_links::Card) -> tga_notes::Page {
    tga_notes::Page {
        title: card.title.clone(),
        site: card.site.clone(),
        date: card.date.clone(),
        text: card.text.clone(),
    }
}

/// Fill `rows`' pages from what was fetched before; the links never fetched,
/// or that failed for a reason that may pass, are returned, each once.
fn kept_pages(
    pages: &tga_links::Pages,
    rows: &mut [tga_notes::Row],
    links: &[(usize, Vec<tga_links::Link>)],
) -> Vec<tga_links::Link> {
    let mut todo: Vec<tga_links::Link> = Vec::new();
    for (row, list) in links {
        rows[*row].pages = list
            .iter()
            .filter_map(|l| pages.get(&l.url))
            .filter(|c| c.readable())
            .map(page_of)
            .collect();
        for l in list {
            if pages.wants(l) && !todo.iter().any(|t| t.url == l.url) {
                todo.push(l.clone());
            }
        }
    }
    todo
}

/// The language a page is asked for in: the summary's, and none when it is
/// written in whatever the chat is.
fn page_lang(lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::Serbian => Some("sr"),
        Lang::English => Some("en"),
        Lang::AsChat => None,
    }
}

/// Put the pages the range's messages linked into their rows: what was
/// fetched before at once, the rest fetched now (`tga-links`, ReVision's
/// system). **This goes out to the internet**, which is why it is a setting
/// and off until it is turned on. Links are an extra, so a page that cannot
/// be had is counted and the summary goes on; only a stop ends the run.
/// `say` takes the narration, which names counts and never a link.
pub(crate) fn read_links(
    chat: &Chat,
    rows: &mut [tga_notes::Row],
    lang: Lang,
    cancel: &AtomicBool,
    say: &dyn Fn(String),
) -> Result<(), String> {
    let links = chat.links(rows);
    if links.is_empty() {
        return Ok(());
    }
    let mut pages = pages_at(&chat.home);
    let todo = kept_pages(&pages, rows, &links);
    if !todo.is_empty() {
        let started = Instant::now();
        let total = todo.len();
        say(format!("Reading linked pages: 0 of {total}"));
        // A linked file is read as an attached one is.
        let fetcher = tga_links::Fetcher::new(
            page_lang(lang),
            Box::new(|ext, bytes| {
                tga_docs::extract_bytes(bytes, &format!("linked.{ext}")).unwrap_or_default()
            }),
        );
        let mut counts: std::collections::BTreeMap<&'static str, usize> = Default::default();
        let mut done = 0;
        fetcher.fetch_all(todo, cancel, &mut |card| {
            *counts.entry(card.status.word()).or_default() += 1;
            pages.put(card);
            done += 1;
            if done % 5 == 0 {
                pages.save();
                say(format!("Reading linked pages: {done} of {total}"));
            }
        });
        pages.save();
        let read = counts.remove("read").unwrap_or(0);
        let rest: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
        let msg = format!(
            "Read {read} of {done} linked pages in {:.0} s{}",
            started.elapsed().as_secs_f64(),
            if rest.is_empty() {
                String::new()
            } else {
                format!("; not read: {}", rest.join(", "))
            }
        );
        say(msg);
        if cancel.load(Ordering::Relaxed) {
            return Err(tga_sum::Error::Cancelled.to_string());
        }
        kept_pages(&pages, rows, &links);
    }
    Ok(())
}

/// "The last 24 hours" of a chat: see [`Chat::last_hours`].
pub const DAY_SECS: i64 = 24 * 60 * 60;

/// The 24 hours before `end` on this machine's clock, whatever a chat has in
/// them: what is after, and the days they fall on. For a span counted from
/// now, which must say "nothing was said" rather than wait for a message.
pub fn clock_hours(end: i64) -> (i64, NaiveDate, NaiveDate) {
    use chrono::TimeZone;
    let day = |t: i64| {
        chrono::Local
            .timestamp_opt(t, 0)
            .single()
            .map_or_else(|| chrono::Local::now().date_naive(), |d| d.date_naive())
    };
    let after = end - DAY_SECS;
    (after, day(after + 1), day(end))
}

/// The day `t` (unix seconds) falls on, on this machine's clock.
pub fn local_day(t: i64) -> Option<NaiveDate> {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(t, 0)
        .single()
        .map(|d| d.date_naive())
}

/// What to write.
#[derive(Debug, Clone)]
pub struct Options {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub length: Length,
    pub lang: Lang,
    pub by_topic: bool,
    pub topic: Option<usize>,
    /// Only what was sent after this, in unix seconds: the 24 hours before
    /// the chat's last message ([`Chat::last_hours`]). `from` and `to` are
    /// then the days those hours fall on.
    pub after: Option<i64>,
}

impl Options {
    /// Whether `m` is in the days, and the hours when there are any.
    pub fn keeps(&self, m: &tga_read::Msg) -> bool {
        (self.from..=self.to).contains(&m.when.date()) && self.after.is_none_or(|a| m.unix > a)
    }

    /// The end of the hours asked for, on this machine's clock.
    fn hours_end(&self) -> Option<chrono::DateTime<chrono::Local>> {
        use chrono::TimeZone;
        chrono::Local
            .timestamp_opt(self.after? + DAY_SECS, 0)
            .single()
    }

    /// The days, or the hours, in words: `2026-10-15 – 2026-10-16`, or
    /// `24 hours to 2026-10-16 14:30`.
    pub fn span(&self) -> String {
        if let Some(end) = self.hours_end() {
            return format!("24 hours to {}", end.format("%Y-%m-%d %H:%M"));
        }
        if self.from == self.to {
            self.from.to_string()
        } else {
            format!("{} – {}", self.from, self.to)
        }
    }

    /// The file a summary of these options is saved as, under `home`.
    /// `topics` are the chat's, by number.
    pub fn path(&self, home: &Path, topics: &[String]) -> PathBuf {
        let mut name = if let Some(end) = self.hours_end() {
            format!("{}_24h", end.format("%Y-%m-%d_%H%M"))
        } else if self.from == self.to {
            self.from.to_string()
        } else {
            format!("{}_{}", self.from, self.to)
        };
        if let Some(t) = self.topic {
            // The topic's number as well as its name: two names can make one
            // slug ("Mediji / PR", "Mediji - PR"), and the second summary
            // would be written over the first.
            let topic = topics.get(t).map(String::as_str).unwrap_or_default();
            name.push_str(&format!("_t{}-{}", t + 1, slug(topic)));
        } else if self.by_topic {
            name.push_str("_by-topic");
        }
        name.push_str(&format!("_{}_{}.md", self.length.code(), self.lang.code()));
        home.join("analysis").join("summaries").join(name)
    }
}

/// What comes before a chat's id at the end of a summary's name.
const CHAT_TAG: &str = "_chat-";

/// `path` with the chat's id at the end of its name, when there is one.
pub(crate) fn tagged(path: PathBuf, chat_id: Option<i64>) -> PathBuf {
    let Some(chat_id) = chat_id else { return path };
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{stem}{CHAT_TAG}{chat_id}.md"))
}

/// Whether `db` is one of several databases loose in one folder.
pub(crate) fn shares_its_folder(db: &Path) -> bool {
    let home = crate::refresh::beside(db);
    tga_db::find_all(&home)
        .iter()
        .filter(|p| p.parent() == Some(&home))
        .count()
        > 1
}

/// A topic's name made safe for a filename.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(40).collect();
    if out.is_empty() {
        "topic".into()
    } else {
        out
    }
}

/// The saved file: a header saying what this is, then the summary. `title`
/// and `topics` are the chat's.
pub fn document(
    title: &str,
    topics: &[String],
    options: &Options,
    summary: &Summary,
    written: &str,
) -> String {
    let span = options.span();
    let scope = match options.topic {
        Some(t) => format!(
            "topic “{}”",
            topics.get(t).map(String::as_str).unwrap_or_default()
        ),
        None if options.by_topic => "by topic".into(),
        None => "whole group".into(),
    };
    let lang = match options.lang {
        Lang::Serbian => "Serbian",
        Lang::English => "English",
        Lang::AsChat => "the chat's language",
    };
    let mut out = format!(
        "# {title} · {span}\n\n{scope} · {} · {lang} · {} messages · {} · written {written}\n\n",
        options.length.code(),
        thousands(summary.messages),
        summary.model,
    );
    if summary.failed > 0 {
        out.push_str(&format!(
            "> {} of {} parts got no readable answer from the model and are missing from this summary.\n\n",
            summary.failed, summary.parts
        ));
    }
    if summary.cut {
        out.push_str(
            "> The model reached its length limit, so this summary stops where the limit fell.\n\n",
        );
    }
    out.push_str(&summary.body());
    out.push('\n');
    out
}

// -- the window's side ---------------------------------------------------------

/// What a range will cost, before the model is asked: the window shows it
/// while the dates are being chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Estimate {
    pub messages: usize,
    /// Roughly: the text's length over [`CHARS_PER_TOKEN`], plus each line's
    /// id, time and name. Documents are not in it — they are read only when
    /// the summary is written.
    pub tokens: usize,
    /// Parts the notes pass would cut it into; zero when it fits one call.
    pub parts: usize,
    /// Photos, whose text is read before the summary is written.
    pub photos: usize,
}

/// Gemma's tokenizer on Serbian in Latin script, by eye: three and a bit
/// characters a token. Only the estimate uses it; the cuts are counted.
const CHARS_PER_TOKEN: usize = 3;

/// What a line costs beside its text: `#18234 09:14 Name (re #18200): `.
const LINE_TOKENS: usize = 12;

impl Chat {
    /// `sizes` are the model's that will write it.
    pub fn estimate(&self, options: &Options, sizes: tga_sum::Sizes) -> Estimate {
        let mut e = Estimate::default();
        for m in self
            .export
            .msgs
            .iter()
            .filter(|m| options.keeps(m) && options.topic.is_none_or(|t| m.topic == t))
        {
            e.messages += 1;
            e.photos += usize::from(m.media == "photo");
            e.tokens += m.text.chars().count().min(tga_sum::lines::TEXT_CHARS) / CHARS_PER_TOKEN
                + LINE_TOKENS;
        }
        if e.tokens > sizes.single {
            // A part is cut a little under its budget, at day boundaries.
            e.parts = e.tokens.div_ceil(sizes.part * 9 / 10);
        }
        e
    }
}

/// A summary written earlier, on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub path: PathBuf,
    /// The file's name without `.md`: the range, the scope, the length and
    /// the language, as [`Options::path`] wrote them.
    pub name: String,
    pub modified: Option<std::time::SystemTime>,
}

/// Every summary saved beside an export, newest first. One whose name says it
/// is another chat's than `chat_id` is left out.
pub fn saved(home: &Path, chat_id: Option<i64>) -> Vec<Saved> {
    let Ok(dir) = std::fs::read_dir(home.join("analysis").join("summaries")) else {
        return Vec::new();
    };
    let mut out: Vec<Saved> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .map(|path| Saved {
            name: path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            modified: path.metadata().and_then(|m| m.modified()).ok(),
            path,
        })
        .filter(|s| {
            let of = s
                .name
                .rsplit_once(CHAT_TAG)
                .and_then(|(_, id)| id.parse::<i64>().ok());
            of.is_none() || chat_id.is_none() || of == chat_id
        })
        .collect();
    out.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// Read a chat on a worker: a large database is seconds.
pub fn load(
    path: PathBuf,
    chat: Option<String>,
    wake: crate::job::Wake,
) -> Receiver<Result<Arc<Chat>, String>> {
    let (tx, rx) = channel();
    let tx = crate::job::Waking { tx, wake };
    std::thread::Builder::new()
        .name("tga-summary-read".into())
        .spawn(move || {
            let chat = Chat::open(&path, chat.as_deref())
                .map(Arc::new)
                .map_err(|e| format!("{e:#}"));
            tx.send(chat);
        })
        .expect("the OS refused a worker thread");
    rx
}

/// Where the model is, and how to start it if nothing is there.
#[derive(Debug, Clone)]
pub struct Server {
    pub port: u16,
    /// `None`: use only a server that is already running.
    pub launch: Option<Launch>,
    /// Whether to read the text in the range's photos first.
    pub photos: bool,
    /// The OCR to read them with, on the same port: `None` when its files
    /// were not found beside the model.
    pub ocr: Option<Launch>,
    /// ReVision's Whisper, to write down the range's voice messages and
    /// videos when `photos` is on: `None` when it was not found.
    pub whisper: Option<tga_sum::speech::Whisper>,
    /// ReVision's data folder, whose words for the chat join the chat's own
    /// ([`revision_beside`]): `None` when there is no ReVision beside.
    pub revision: Option<PathBuf>,
    /// Whether to read the pages the range's messages linked first: the one
    /// switch that lets a summary go out to the internet.
    pub links: bool,
}

/// What a summary run tells the window.
#[derive(Debug, Clone)]
pub enum Progress {
    /// What is being waited for: the server starting, the parts being read.
    /// Never a message's text.
    Step(String),
    Event(Event),
    Done(Result<Finished, String>),
}

/// A summary written and saved.
#[derive(Debug, Clone)]
pub struct Finished {
    pub path: PathBuf,
    /// The saved file's whole text, header included.
    pub document: String,
    pub summary: Summary,
    /// Photos in the range whose text could not be read, and so is not in
    /// the summary: no OCR, or another program's model holding the card.
    pub unread_photos: usize,
    /// Recordings in the range not written down, for the same reasons or
    /// because Whisper failed on them.
    pub unheard: usize,
}

/// What a summary is missing, a phrase each: One chat's status line and a
/// catch-up's card say the same.
pub fn missing(
    (failed, parts): (usize, usize),
    cut: bool,
    unread_photos: usize,
    unheard: usize,
) -> Vec<String> {
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let mut out = Vec::new();
    if failed > 0 {
        out.push(format!(
            "{failed} of {parts} parts got no answer and are missing"
        ));
    }
    if cut {
        out.push("the answer hit its length limit and stops short".into());
    }
    if unread_photos > 0 {
        out.push(format!(
            "the text in {unread_photos} photo{} was not read",
            s(unread_photos)
        ));
    }
    if unheard > 0 {
        out.push(format!(
            "{unheard} recording{} not written down",
            s(unheard)
        ));
    }
    out
}

/// A summary being written: its events, and the switch that stops it.
pub struct Job {
    pub events: Receiver<Progress>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    /// Stop now, mid-answer if need be: a summary half-written is not kept,
    /// and the notes of every finished part already are.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Write a summary on a worker. The server is started on it too, if it has to
/// be, so the window never waits for a model to load; the linked pages are
/// read on it, when the server asks for them.
pub fn spawn(
    chat: Arc<Chat>,
    options: Options,
    server: Server,
    keeper: Arc<Keeper>,
    wake: crate::job::Wake,
) -> Job {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let tx = crate::job::Waking { tx, wake };
    std::thread::Builder::new()
        .name("tga-summary".into())
        .spawn(move || {
            let done = write(&chat, &options, &server, &keeper, &flag, &tx);
            keeper.touch();
            tx.send(Progress::Done(done));
        })
        .expect("the OS refused a worker thread");
    Job { events: rx, cancel }
}

fn write(
    chat: &Chat,
    options: &Options,
    server: &Server,
    keeper: &Keeper,
    cancel: &AtomicBool,
    tx: &crate::job::Waking<Progress>,
) -> Result<Finished, String> {
    let client = Client::new(server.port);
    let mut rows = chat.rows_for(options);
    if rows.is_empty() {
        return Err(format!("Nothing was said in {}.", options.span()));
    }
    // The pages first: they need no model, and the server may still be
    // loading for nothing if the run is stopped while they are read.
    if server.links {
        read_links(chat, &mut rows, options.lang, cancel, &|s| {
            tx.send(Progress::Step(s))
        })?;
    }
    // The photos before Gemma: the card holds one model at a time, and the
    // OCR is the small one to load and unload.
    let (unread_photos, unheard) = if server.photos {
        let say = |s| tx.send(Progress::Step(s));
        let unread = read_photos(chat, &mut rows, server, keeper, cancel, &say)?;
        (
            unread,
            read_speech(chat, &mut rows, server, keeper, cancel, &say)?,
        )
    } else {
        (0, 0)
    };
    keeper
        .ensure(
            &client,
            server.launch.as_ref(),
            Want::Gemma,
            cancel,
            &mut |s| tx.send(Progress::Step(s)),
        )
        .map_err(|e| match e {
            tga_sum::Error::NoServer(port) if server.launch.is_none() => format!(
                "Nothing is serving on 127.0.0.1:{port}, and there is no llama-server and \
                 model to start: the models folder lacks one or the other. Settings › \
                 Summaries › How to add a model says what goes there."
            ),
            e => e.to_string(),
        })?;
    let topics = chat.topics();
    let words = chat.words_with(server.revision.as_deref());
    let request = Request {
        chat: chat.title(),
        rows: &rows,
        topics: &topics,
        forum: chat.forum(),
        by_topic: options.by_topic && options.topic.is_none(),
        length: options.length,
        lang: options.lang,
        from: options.from,
        to: options.to,
        words: &words,
    };
    let cache = Cache::at(&chat.home.join("analysis").join("summaries").join("cache"));
    let summary = tga_sum::summarise(&client, &request, &cache, cancel, &mut |e| {
        keeper.touch();
        tx.send(Progress::Event(e));
    })
    .map_err(|e| e.to_string())?;

    let path = chat.summary_path(options);
    let written = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let document = document(chat.title(), &chat.topics(), options, &summary, &written);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&path, &document).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Finished {
        path,
        document,
        summary,
        unread_photos,
        unheard,
    })
}

/// What a question tells the window.
#[derive(Debug, Clone)]
pub enum Reply {
    /// What is being waited for. Never a message's text.
    Step(String),
    Event(Event),
    Done(Result<Answered, String>),
}

/// A question answered.
#[derive(Debug, Clone)]
pub struct Answered {
    pub answer: String,
    /// What the answer rested on, kept for the next question about the same
    /// days.
    pub grounding: Arc<Grounding>,
}

/// A question being answered: its events, and the switch that stops it.
pub struct Asking {
    pub events: Receiver<Reply>,
    cancel: Arc<AtomicBool>,
}

impl Asking {
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Answer `question` about the days `options` names, on a worker. The days
/// are read first unless `grounding` already holds them; photos read before
/// are in it, and none are read for a question.
#[allow(clippy::too_many_arguments)]
pub fn ask(
    chat: Arc<Chat>,
    options: Options,
    server: Server,
    keeper: Arc<Keeper>,
    grounding: Option<Arc<Grounding>>,
    history: Vec<Turn>,
    question: String,
    wake: crate::job::Wake,
) -> Asking {
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let tx = crate::job::Waking { tx, wake };
    std::thread::Builder::new()
        .name("tga-summary-ask".into())
        .spawn(move || {
            let done = answer(
                &chat, &options, &server, &keeper, grounding, &history, &question, &flag, &tx,
            );
            keeper.touch();
            tx.send(Reply::Done(done));
        })
        .expect("the OS refused a worker thread");
    Asking { events: rx, cancel }
}

#[allow(clippy::too_many_arguments)]
fn answer(
    chat: &Chat,
    options: &Options,
    server: &Server,
    keeper: &Keeper,
    grounding: Option<Arc<Grounding>>,
    history: &[Turn],
    question: &str,
    cancel: &AtomicBool,
    tx: &crate::job::Waking<Reply>,
) -> Result<Answered, String> {
    let client = Client::new(server.port);
    keeper
        .ensure(
            &client,
            server.launch.as_ref(),
            Want::Gemma,
            cancel,
            &mut |s| tx.send(Reply::Step(s)),
        )
        .map_err(|e| e.to_string())?;
    let topics = chat.topics();
    // **Only when the days are to be read.** Building the rows reads and
    // parses every document in the range, and a follow-up question rests on
    // the grounding already made of them: `tga_sum::answer` reads the chat's
    // name and the days from the request, never its rows.
    let rows = match &grounding {
        Some(_) => Vec::new(),
        None => {
            let mut rows = chat.rows_for(options);
            if let Some(ocr) = &server.ocr {
                let pictures = chat.pictures(&rows);
                kept_readings(
                    &readings_at(&chat.home),
                    &file_name(&ocr.model),
                    &mut rows,
                    pictures,
                );
            }
            // Pages fetched before; a question fetches none, as it reads
            // no photos.
            if server.links {
                let links = chat.links(&rows);
                kept_pages(&pages_at(&chat.home), &mut rows, &links);
            }
            kept_speech(chat, server.whisper.as_ref(), &mut rows);
            rows
        }
    };
    let words = chat.words_with(server.revision.as_deref());
    let request = Request {
        chat: chat.title(),
        rows: &rows,
        topics: &topics,
        forum: chat.forum(),
        by_topic: false,
        length: options.length,
        lang: options.lang,
        from: options.from,
        to: options.to,
        words: &words,
    };
    let grounding = match grounding {
        Some(g) => g,
        None => {
            if rows.is_empty() {
                return Err(format!("Nothing was said in {}.", options.span()));
            }
            tx.send(Reply::Step("Reading the days".into()));
            let cache = Cache::at(&chat.home.join("analysis").join("summaries").join("cache"));
            let g = tga_sum::ground(&client, &request, &cache, cancel, &mut |e| {
                keeper.touch();
                match e {
                    Event::Say(s) => tx.send(Reply::Step(s)),
                    Event::Part { done, of, .. } => tx.send(Reply::Step(format!(
                        "Reading the days: part {done} of {of}"
                    ))),
                    _ => {}
                }
            })
            .map_err(|e| e.to_string())?;
            Arc::new(g)
        }
    };
    tx.send(Reply::Step("Answering".into()));
    let answer = tga_sum::answer(
        &client,
        &request,
        &grounding,
        history,
        question,
        cancel,
        &mut |e| {
            keeper.touch();
            tx.send(Reply::Event(e));
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(Answered { answer, grounding })
}

/// Put the text of the range's photos into their rows: what was read before
/// at once, the rest by the OCR, started for it if need be. Photos are an
/// extra, so an OCR that cannot be had is said and the summary goes on
/// without them; only a stop ends the run. How many were left unread. `say`
/// takes the narration, which names counts and never a message.
pub fn read_photos(
    chat: &Chat,
    rows: &mut [tga_notes::Row],
    server: &Server,
    keeper: &Keeper,
    cancel: &AtomicBool,
    say: &dyn Fn(String),
) -> Result<usize, String> {
    let pictures = chat.pictures(rows);
    if pictures.is_empty() {
        return Ok(0);
    }
    let count = pictures.len();
    let Some(ocr) = &server.ocr else {
        say(format!(
            "{count} photos not read: no PaddleOCR-VL beside the model"
        ));
        return Ok(count);
    };
    let mut readings = readings_at(&chat.home);
    let todo = kept_readings(&readings, &file_name(&ocr.model), rows, pictures);
    if todo.is_empty() {
        return Ok(0);
    }
    let client = Client::new(server.port);
    // Another program's server — a Gemma, usually — is never stopped
    // from here; the view offers that, as a press.
    if !keeper.running_on(server.port) && client.healthy() {
        if let Ok(props) = client.props() {
            if !tga_sum::ocr::is_ocr(&props.model) {
                say(format!(
                    "{} photos not read: another program's model server has {} loaded \
                     and holds the card. Stop it in the Summaries view to read them.",
                    todo.len(),
                    props.model
                ));
                return Ok(todo.len());
            }
        }
    }
    if let Err(e) = keeper.ensure(&client, Some(ocr), Want::Ocr, cancel, &mut |s| say(s)) {
        if matches!(e, tga_sum::Error::Cancelled) {
            return Err(e.to_string());
        }
        say(format!("{} photos not read: {e}", todo.len()));
        return Ok(todo.len());
    }
    let started = Instant::now();
    let (mut done, mut with_text, mut unread) = (0, 0, 0);
    for batch in todo.chunks(PHOTO_BATCH) {
        let photos: Vec<Photo> = batch
            .iter()
            .filter_map(|(_, key, picture)| {
                Some(Photo {
                    key: key.clone(),
                    bytes: chat.bytes(picture)?,
                })
            })
            .collect();
        let read = tga_sum::ocr::read_all(&client, photos, cancel).map_err(|e| e.to_string())?;
        for (row, key, _) in batch {
            match read.get(key) {
                Some(text) => {
                    rows[*row].photo_text = text.clone();
                    with_text += usize::from(!text.is_empty());
                }
                None => unread += 1,
            }
        }
        readings.extend(read);
        readings.save();
        keeper.touch();
        done += batch.len();
        say(format!("Reading photos: {done} of {}", todo.len()));
    }
    say(format!(
        "Read {done} photos in {:.0} s, {with_text} with text; {} read before",
        started.elapsed().as_secs_f64(),
        count - todo.len()
    ));
    Ok(unread)
}

/// Put what was said in the range's voice messages and videos into their
/// rows: what was written down before at once, the rest by ReVision's Whisper
/// (`tga_sum::speech`). The card holds one model, so the model server this
/// program started is stopped first — never another program's, which leaves
/// the recordings unheard, said. Like the photos, an extra: only a stop ends
/// the run. How many were left unheard.
///
/// **Each is kept as soon as it is heard**, so a stopped run hears none
/// twice. Serbian speech still waits for Gemma then, and is kept as heard
/// ([`unstitched`]) until it is stitched, by this run or the next.
pub fn read_speech(
    chat: &Chat,
    rows: &mut [tga_notes::Row],
    server: &Server,
    keeper: &Keeper,
    cancel: &AtomicBool,
    say: &dyn Fn(String),
) -> Result<usize, String> {
    let recordings = chat.recordings(rows);
    let missing = rows
        .iter()
        .filter(|r| tga_sum::speech::KINDS.contains(&r.media.as_str()))
        .count()
        .saturating_sub(recordings.len());
    if missing > 0 {
        say(format!(
            "{missing} recordings not heard: not downloaded (over the export's size limit, or media off)"
        ));
    }
    if recordings.is_empty() {
        return Ok(0);
    }
    let count = recordings.len();
    let Some(whisper) = &server.whisper else {
        say(format!(
            "{count} recordings not heard: no Whisper beside the models folder"
        ));
        return Ok(count);
    };
    let mut heard = speech_at(&chat.home);
    let todo = kept_heard(&heard, &whisper.setup(), rows, recordings);
    if todo.is_empty() {
        return Ok(0);
    }
    let client = Client::new(server.port);
    let started = Instant::now();
    let waiting = |heard: &Readings| -> Vec<(String, Heard)> {
        let mut keys: Vec<&String> = todo.iter().map(|(_, key, _)| key).collect();
        keys.sort();
        keys.dedup();
        keys.into_iter()
            .filter_map(|k| Some((k.clone(), Heard::from_json(heard.get(&unstitched(k))?)?)))
            .collect()
    };
    let before: HashSet<String> = waiting(&heard).into_iter().map(|(k, _)| k).collect();
    let unheard_yet = || todo.iter().filter(|(_, key, _)| !before.contains(key));
    let total = unheard_yet().count();
    if total > 0 {
        if !keeper.running_on(server.port) && client.healthy() {
            say(format!(
                "{} recordings not heard: another program's model server holds the card. \
                 Stop it in the Summaries view to hear them.",
                todo.len()
            ));
            return Ok(todo.len());
        }
        keeper.stop();
        let mut items = unheard_yet().filter_map(|(row, key, file)| {
            Some(tga_sum::speech::Recording {
                key: key.clone(),
                bytes: chat.bytes(file)?,
                suffix: suffix_of(&rows[*row].media),
            })
        });
        tga_sum::speech::transcribe_all(
            whisper,
            total,
            &mut items,
            cancel,
            &mut |key, h| {
                if h.alt.is_empty() {
                    heard.put(key, h.text());
                } else {
                    heard.put(unstitched(&key), h.to_json());
                }
                heard.save();
            },
            &mut |s| say(s),
        )
        .map_err(|e| e.to_string())?;
    }
    // Serbian speech has a second version: Gemma, which the summary loads
    // next anyway, stitches the two. Without it the plain one stays.
    let mut twice = waiting(&heard);
    if !twice.is_empty() {
        match keeper.ensure(
            &client,
            server.launch.as_ref(),
            Want::Gemma,
            cancel,
            &mut |s| say(s),
        ) {
            Ok(_) => {
                say(format!("Stitching {} Serbian transcripts", twice.len()));
                for (key, h) in &mut twice {
                    match tga_sum::speech::stitch(&client, h, cancel) {
                        Ok(stitched) => {
                            if let Some(lines) = stitched {
                                h.lines = lines;
                            }
                            heard.put(key.clone(), h.text());
                            heard.remove(&unstitched(key));
                            heard.save();
                        }
                        Err(tga_sum::Error::Cancelled) => {
                            return Err(tga_sum::Error::Cancelled.to_string())
                        }
                        // The plain transcripts stay: stitching only improves them.
                        Err(e) => {
                            say(format!("Serbian transcripts not stitched: {e}"));
                            break;
                        }
                    }
                }
            }
            Err(tga_sum::Error::Cancelled) => return Err(tga_sum::Error::Cancelled.to_string()),
            Err(e) => say(format!("Serbian transcripts not stitched: {e}")),
        }
        for (key, h) in &twice {
            if heard.get(key).is_none() {
                heard.put(key.clone(), h.text());
                heard.remove(&unstitched(key));
            }
        }
        heard.save();
    }
    let (mut with_text, mut unheard) = (0, 0);
    for (row, key, _) in &todo {
        match heard.get(key) {
            Some(text) => {
                rows[*row].speech_text = text.to_string();
                with_text += usize::from(!text.is_empty());
            }
            None => unheard += 1,
        }
    }
    say(format!(
        "Heard {} recordings in {:.0} s, {with_text} with speech; {} heard before",
        todo.len() - unheard,
        started.elapsed().as_secs_f64(),
        count - todo.len()
    ));
    Ok(unheard)
}

/// What a recording is kept under while its two Serbian versions wait to be
/// stitched: beside `key`, which a finished transcript has.
fn unstitched(key: &str) -> String {
    format!("{key}:unstitched")
}

/// What was heard before, into its rows; the recordings still to hear, with
/// the key each will be kept under.
fn kept_heard(
    heard: &Readings,
    setup: &str,
    rows: &mut [tga_notes::Row],
    recordings: Vec<(usize, String, Picture)>,
) -> Vec<(usize, String, Picture)> {
    let mut todo = Vec::new();
    for (row, name, file) in recordings {
        let key = Readings::key(setup, &name);
        match heard.get(&key) {
            Some(text) => rows[row].speech_text = text.to_string(),
            None => todo.push((row, key, file)),
        }
    }
    todo
}

/// Only what was heard before: a question and the command line start no
/// Whisper.
fn kept_speech(
    chat: &Chat,
    whisper: Option<&tga_sum::speech::Whisper>,
    rows: &mut [tga_notes::Row],
) {
    let Some(whisper) = whisper else { return };
    let recordings = chat.recordings(rows);
    if !recordings.is_empty() {
        kept_heard(&speech_at(&chat.home), &whisper.setup(), rows, recordings);
    }
}

/// The suffix a recording is saved under for Whisper's decoder.
fn suffix_of(media: &str) -> String {
    match media {
        "voice_message" => ".ogg",
        "audio_file" => ".mp3",
        _ => ".mp4",
    }
    .to_string()
}

/// The transcripts kept beside an export, in the photos' format.
fn speech_at(home: &Path) -> Readings {
    Readings::at(
        &home
            .join("analysis")
            .join("summaries")
            .join("cache")
            .join("speech.json"),
    )
}

/// Run as a command. `args` is what followed `summarise`.
/// The `summarise` command line. `models` is Settings › Summaries' models
/// folder, where the OCR's file name — which keys the photos read before —
/// comes from.
pub fn run(args: Vec<String>, models: &Path) -> Result<()> {
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print!("{USAGE}");
        return Ok(());
    }
    let path = PathBuf::from(&args[0]);
    if args[0].starts_with("--") {
        bail!("Name the database or export folder first.\n\n{USAGE}");
    }
    let mut from: Option<NaiveDate> = None;
    let mut to: Option<NaiveDate> = None;
    let mut length = Length::Short;
    let mut lang = Lang::Serbian;
    let mut by_topic = false;
    let mut topic: Option<String> = None;
    let mut chat: Option<String> = None;
    let mut port: u16 = 8080;
    let mut out: Option<PathBuf> = None;
    let mut cache = true;
    let mut any_model = false;
    let mut last_day = false;
    let mut input: Option<PathBuf> = None;
    let mut links = false;

    let day = |v: Option<&String>, flag: &str| -> Result<NaiveDate> {
        let v = v.with_context(|| format!("{flag} needs a day, YYYY-MM-DD"))?;
        NaiveDate::parse_from_str(v, "%Y-%m-%d")
            .with_context(|| format!("{flag} {v}: not a day, YYYY-MM-DD"))
    };
    let mut rest = args[1..].iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--from" => from = Some(day(rest.next(), "--from")?),
            "--to" => to = Some(day(rest.next(), "--to")?),
            "--short" => length = Length::Short,
            "--detailed" => length = Length::Detailed,
            "--sections" => length = Length::Sections,
            "--brief" => length = Length::Brief,
            "--by-topic" => by_topic = true,
            "--topic" => topic = Some(rest.next().context("--topic needs a name")?.clone()),
            "--lang" => {
                let v = rest.next().context("--lang needs sr, en or chat")?;
                lang = Lang::parse(v).with_context(|| format!("--lang {v}: sr, en or chat"))?;
            }
            "--chat" => {
                chat = Some(
                    rest.next()
                        .context("--chat needs a chat id or title")?
                        .clone(),
                )
            }
            "--port" => {
                let v = rest.next().context("--port needs a number")?;
                port = v
                    .parse()
                    .with_context(|| format!("--port {v}: not a port"))?;
            }
            "--out" => out = Some(PathBuf::from(rest.next().context("--out needs a path")?)),
            "--no-cache" => cache = false,
            "--any-model" => any_model = true,
            "--last-24h" => last_day = true,
            "--links" => links = true,
            "--input" => input = Some(PathBuf::from(rest.next().context("--input needs a path")?)),
            other => bail!("Unknown option: {other}\n\n{USAGE}"),
        }
    }
    match (from, last_day) {
        (Some(_), true) => bail!("--from and --last-24h: one or the other"),
        (None, false) => bail!("--from is needed: the first day to summarise"),
        _ => {}
    }
    if let (Some(from), Some(to)) = (from, to) {
        if to < from {
            bail!("--to {to} is before --from {from}");
        }
    }
    if by_topic && topic.is_some() {
        bail!("--by-topic and --topic: one or the other");
    }

    // The server first: reading a large chat takes seconds, and finding out
    // after that there is nothing to talk to is a poor way to spend them.
    // `--input` asks no model.
    let client = Client::new(port);
    let props = if input.is_some() {
        None
    } else {
        if !client.healthy() {
            bail!(
                "No model server is answering on 127.0.0.1:{port}. Start Gemma first \
                 (the window's Summaries view does), or pass --port."
            );
        }
        let props = client.props()?;
        if !any_model && !props.model.to_lowercase().contains("gemma") {
            bail!(
                "The server on 127.0.0.1:{port} has {} loaded, not Gemma. The prompts and \
                 sampling are tuned for Gemma; pass --any-model to use it anyway.",
                if props.model.is_empty() {
                    "an unnamed model"
                } else {
                    &props.model
                }
            );
        }
        Some(props)
    };

    let started = Instant::now();
    let chat = Chat::open(&path, chat.as_deref())?;
    let topic = match &topic {
        None => None,
        Some(_) if !chat.forum() => bail!("--topic: {} is not a forum", chat.title()),
        Some(name) => Some(chat.topic(name).with_context(|| {
            format!(
                "no topic {name:?}; the topics are: {}",
                chat.topics().join(", ")
            )
        })?),
    };
    if by_topic && !chat.forum() {
        bail!(
            "--by-topic: {} is not a forum, so it has no topics to split by",
            chat.title()
        );
    }
    let (from, to, after) = match from {
        Some(from) => (from, to.unwrap_or(from), None),
        None => {
            let (after, from, to) = chat.last_hours().context("the chat has no messages")?;
            (from, to, Some(after))
        }
    };
    let options = Options {
        from,
        to,
        length,
        lang,
        by_topic,
        topic,
        after,
    };
    let mut rows = chat.rows_for(&options);
    eprintln!(
        "  read {} messages in {:.1} s; {} in the range",
        thousands(chat.export.msgs.len()),
        started.elapsed().as_secs_f64(),
        thousands(rows.len())
    );
    // Photos the window has read before; the command line starts no OCR,
    // since the one server holds Gemma.
    let pictures = chat.pictures(&rows);
    let ocr = tga_sum::ocr::files_in(models);
    if let (false, Some((model, ..))) = (pictures.is_empty(), ocr) {
        let count = pictures.len();
        let left = kept_readings(
            &readings_at(&chat.home),
            &file_name(&model),
            &mut rows,
            pictures,
        );
        eprintln!(
            "  {count} photos, {} read before; the window's Summaries view reads the rest",
            count - left.len()
        );
    }
    kept_speech(&chat, tga_sum::speech::find(models).as_ref(), &mut rows);
    let never = AtomicBool::new(false);
    if links {
        read_links(&chat, &mut rows, lang, &never, &|s| eprintln!("  {s}"))
            .map_err(anyhow::Error::msg)?;
    }
    if rows.is_empty() {
        let span = chat
            .span()
            .map(|(a, b)| format!(" The chat runs from {a} to {b}."))
            .unwrap_or_default();
        bail!("Nothing was said in {}.{span}", options.span());
    }

    let topics = chat.topics();
    let words = chat.words_with(revision_beside(models).as_deref());
    let request = Request {
        chat: chat.title(),
        rows: &rows,
        topics: &topics,
        forum: chat.forum(),
        by_topic,
        length,
        lang,
        from,
        to,
        words: &words,
    };
    let cache = if cache {
        Cache::at(&chat.home.join("analysis").join("summaries").join("cache"))
    } else {
        Cache::none()
    };
    if let Some(input) = input {
        let (system, messages) =
            tga_sum::one_call(&request).context("nothing was said in these days")?;
        std::fs::write(
            &input,
            format!("=== system ===\n{system}\n\n=== user ===\n{messages}\n"),
        )
        .with_context(|| format!("writing {}", input.display()))?;
        eprintln!(
            "  the prompt and {} messages, as one call reads them: {}",
            thousands(rows.len()),
            input.display()
        );
        return Ok(());
    }
    let props = props.expect("asked for unless --input");
    let mut stdout = std::io::stdout();
    eprintln!(
        "  model {} on 127.0.0.1:{port}, {} tokens of context",
        props.model, props.n_ctx
    );
    let summary = tga_sum::summarise(
        &client,
        &request,
        &cache,
        &never,
        &mut |event| match event {
            Event::Say(s) => eprintln!("  {s}"),
            Event::Part {
                done,
                of,
                cached: true,
                ..
            } => eprintln!("  part {done}/{of}  kept from an earlier run"),
            Event::Part {
                done,
                of,
                secs,
                timings,
                ..
            } => {
                let t = timings.unwrap_or_default();
                eprintln!(
                    "  part {done}/{of}  {secs:.1} s  {} tokens in at {:.0}/s, {} out at {:.1}/s",
                    t.prompt_tokens, t.prefill_tps, t.gen_tokens, t.gen_tps
                );
            }
            Event::Section(Some(name)) => {
                let _ = write!(stdout, "\n## {name}\n\n");
            }
            Event::Section(None) => {
                let _ = writeln!(stdout);
            }
            Event::Text(piece) => {
                let _ = write!(stdout, "{piece}");
                let _ = stdout.flush();
            }
            Event::Written(t) => {
                let _ = writeln!(stdout);
                eprintln!(
                    "  written: {} tokens in at {:.0}/s, {} out at {:.1}/s",
                    t.prompt_tokens, t.prefill_tps, t.gen_tokens, t.gen_tps
                );
            }
        },
    )?;

    let path = out.unwrap_or_else(|| chat.summary_path(&options));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let written = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    std::fs::write(
        &path,
        document(chat.title(), &chat.topics(), &options, &summary, &written),
    )
    .with_context(|| format!("writing {}", path.display()))?;
    if summary.failed > 0 {
        eprintln!(
            "  warning: {} of {} parts got no readable answer and are missing from the summary",
            summary.failed, summary.parts
        );
    }
    if summary.cut {
        eprintln!("  warning: the model reached its length limit; the summary stops there");
    }
    eprintln!(
        "  {:.0} s in all; saved {}",
        started.elapsed().as_secs_f64(),
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_words_are_read_for_the_groups_its_projects_hold() {
        let data = std::env::temp_dir().join(format!("tga-run-revision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let models = data.join("models");
        std::fs::create_dir_all(&models).unwrap();
        assert_eq!(revision_beside(&models), None);
        let project = data.join("open").join("blokade-1");
        std::fs::create_dir_all(project.join("project")).unwrap();
        std::fs::write(
            project.join("groups.json"),
            r#"{"root": "x", "groups": ["ЦМШ", "DHL"]}"#,
        )
        .unwrap();
        std::fs::write(
            project.join("project").join("edits.json"),
            r#"{"words": {
                "a": {"term": "SSD", "full": "Svesrpski sastanak delegata", "def": "Svesrpski sastanak delegata", "kind": "abbr"},
                "b": {"term": "mracnipesnik", "full": "Strahinja Filozofski", "def": "", "kind": "name"},
                "c": {"term": "kostamasinski", "full": "", "def": "", "kind": "name"},
                "d": {"term": "RJIL", "full": "Radna jedinica za informisanje", "def": "piše saopštenja", "kind": "abbr"}
            }}"#,
        )
        .unwrap();
        let data_dir = revision_beside(&models).unwrap();
        let words = revision_words(&data_dir, "ЦМШ");
        let lines: Vec<String> = words
            .iter()
            .map(|w| format!("{} = {}", w.term, w.means))
            .collect();
        assert_eq!(
            lines,
            [
                "mracnipesnik = the sender mracnipesnik, who is Strahinja Filozofski",
                "RJIL = Radna jedinica za informisanje: piše saopštenja",
                "SSD = Svesrpski sastanak delegata",
            ]
        );
        assert!(revision_words(&data_dir, "another chat").is_empty());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_poll_reads_as_its_question_and_answers() {
        let answer = |text: &str, voters| tga_read::PollAnswer {
            text: text.into(),
            voters,
        };
        let mut poll = tga_read::Poll {
            question: "Govor".into(),
            closed: false,
            total_voters: 61,
            answers: vec![answer("Da", 0), answer("Ne", 0)],
        };
        assert_eq!(
            poll_text(&poll),
            "[poll \"Govor\": Da / Ne, 61 voters, result not shown]"
        );
        poll.answers = vec![answer("Da", 40), answer("Ne", 21)];
        poll.closed = true;
        assert_eq!(
            poll_text(&poll),
            "[poll \"Govor\": Da (40) / Ne (21), 61 voters, closed]"
        );
    }

    /// The committed synthetic export, which names nobody, in a folder of its
    /// own.
    fn synthetic(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tga-run-summary-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tga-report/tests/synthetic/result.json");
        std::fs::copy(fixture, dir.join("result.json")).unwrap();
        dir
    }

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn a_range_is_calendar_days_both_inclusive_by_the_wall_clock() {
        let dir = synthetic("range");
        let chat = Chat::open(&dir, None).unwrap();
        let ids = |a, b| {
            chat.rows(day(a), day(b), None)
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("2025-01-02", "2025-01-02"), vec![1, 2]);
        // 23:40 local is the 4th, whatever day it is in UTC.
        assert_eq!(ids("2025-01-04", "2025-01-04"), vec![3]);
        assert_eq!(ids("2025-01-03", "2025-01-03"), Vec::<i64>::new());
        assert_eq!(ids("2025-01-01", "2025-01-31"), vec![1, 2, 3]);
        assert_eq!(chat.span(), Some((day("2025-01-02"), day("2025-01-04"))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_last_24_hours_end_at_the_last_message_not_now() {
        let dir = synthetic("hours");
        let chat = Chat::open(&dir, None).unwrap();
        let (after, from, to) = chat.last_hours().unwrap();
        let newest = chat.export.msgs.iter().map(|m| m.unix).max().unwrap();
        assert_eq!(after, newest - DAY_SECS);
        // 1 and 2 are two days before 3, so only 3 is in its last day.
        assert_eq!((from, to), (day("2025-01-04"), day("2025-01-04")));
        let o = Options {
            from,
            to,
            length: Length::Brief,
            lang: Lang::English,
            by_topic: false,
            topic: None,
            after: Some(after),
        };
        assert_eq!(
            chat.rows_for(&o).iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(chat.estimate(&o, tga_sum::Sizes::of("")).messages, 1);
        // Named by the hour it ends on, so two days' last hours never share
        // a file.
        let name = o.path(Path::new("H"), &chat.topics());
        let name = name.file_name().unwrap().to_string_lossy();
        assert!(name.ends_with("_24h_brief_en.md"), "{name}");
        assert!(o.span().starts_with("24 hours to "), "{}", o.span());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_row_keeps_its_whole_text_its_reply_and_its_sender() {
        let dir = synthetic("row");
        let chat = Chat::open(&dir, None).unwrap();
        let rows = chat.rows(day("2025-01-02"), day("2025-01-02"), None);
        assert_eq!(rows[1].who, "Bob");
        assert_eq!(rows[1].re, Some(1));
        assert_eq!(rows[1].text, "ok https://example.com #kolab");
        assert!(!chat.forum());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_file_name_says_range_scope_length_and_language() {
        let dir = synthetic("name");
        let chat = Chat::open(&dir, None).unwrap();
        let mut o = Options {
            from: day("2025-01-02"),
            to: day("2025-01-02"),
            length: Length::Detailed,
            lang: Lang::English,
            by_topic: false,
            topic: None,
            after: None,
        };
        let home = Path::new("H");
        let name = |o: &Options| {
            o.path(home, &chat.topics())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(name(&o), "2025-01-02_detailed_en.md");
        o.to = day("2025-01-04");
        o.by_topic = true;
        assert_eq!(name(&o), "2025-01-02_2025-01-04_by-topic_detailed_en.md");
        o.by_topic = false;
        o.topic = Some(0);
        assert_eq!(
            name(&o),
            format!(
                "2025-01-02_2025-01-04_t1-{}_detailed_en.md",
                slug(&chat.topics()[0])
            )
        );
        assert_eq!(
            o.path(home, &chat.topics()).parent().unwrap(),
            Path::new("H").join("analysis").join("summaries")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn two_databases_in_one_folder_keep_their_summaries_apart() {
        let dir = synthetic("shared");
        let mut chat = Chat::open(&dir, None).unwrap();
        let o = Options {
            from: day("2025-01-02"),
            to: day("2025-01-02"),
            length: Length::Short,
            lang: Lang::English,
            by_topic: false,
            topic: None,
            after: None,
        };
        chat.chat_id = Some(7);
        let plain = o.path(&dir, &chat.topics());
        assert_eq!(chat.summary_path(&o), plain, "alone, as ever");
        chat.shared = true;
        let own = chat.summary_path(&o);
        assert!(own.ends_with("2025-01-02_short_en_chat-7.md"), "{own:?}");

        // Saved under the plain name: found when it is this chat's.
        assert_eq!(chat.saved_summary(&o), None);
        std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
        std::fs::write(&plain, "# Somebody else · 2025-01-02\n").unwrap();
        assert_eq!(chat.saved_summary(&o), None);
        std::fs::write(&plain, format!("# {} · 2025-01-02\n", chat.title())).unwrap();
        assert_eq!(chat.saved_summary(&o), Some(plain.clone()));
        std::fs::write(&own, "# x\n").unwrap();
        assert_eq!(chat.saved_summary(&o), Some(own.clone()));
        chat.shared = false;
        assert_eq!(chat.saved_summary(&o), Some(own));
        // The other chat's list has the plain one and not this chat's.
        let names = |id| saved(&dir, Some(id)).len();
        assert_eq!((names(7), names(8)), (2, 1));

        // What sharing is: another database loose beside it, not one in a
        // folder of its own below.
        let root = dir.join("dbs");
        std::fs::create_dir_all(root.join("B")).unwrap();
        for f in ["A.sqlite", "B/B.sqlite"] {
            std::fs::write(root.join(f), b"").unwrap();
        }
        assert!(!shares_its_folder(&root.join("A.sqlite")));
        std::fs::write(root.join("C.sqlite"), b"").unwrap();
        assert!(shares_its_folder(&root.join("A.sqlite")));
        assert!(!shares_its_folder(&root.join("B").join("B.sqlite")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_photo_on_disk_is_found_and_an_earlier_reading_fills_its_line() {
        let dir = synthetic("photo");
        let chat = Chat::open(&dir, None).unwrap();
        let mut rows = chat.rows(day("2025-01-04"), day("2025-01-04"), None);
        // Named in the JSON, never written: nothing to read.
        assert!(chat.pictures(&rows).is_empty());

        std::fs::create_dir_all(dir.join("photos")).unwrap();
        std::fs::write(dir.join("photos").join("x.jpg"), [0xff, 0xd8, 0xff, 0xe0]).unwrap();
        let pictures = chat.pictures(&rows);
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].1, "file:photos/x.jpg:4");
        assert_eq!(chat.bytes(&pictures[0].2).unwrap().len(), 4);

        let mut readings = readings_at(&chat.home);
        let model = "PaddleOCR-VL-1.5.gguf";
        let key = Readings::key(model, &pictures[0].1);
        readings.extend([(key, "Protest u petak".to_string())].into());
        let found = chat.pictures(&rows);
        assert!(kept_readings(&readings, model, &mut rows, found).is_empty());
        assert_eq!(rows[0].photo_text, "Protest u petak");
        // Another OCR has read nothing yet.
        let found = chat.pictures(&rows);
        assert_eq!(
            kept_readings(&readings, "other.gguf", &mut rows, found).len(),
            1
        );
        let o = Options {
            from: day("2025-01-04"),
            to: day("2025-01-04"),
            length: Length::Short,
            lang: Lang::English,
            by_topic: false,
            topic: None,
            after: None,
        };
        assert_eq!(chat.estimate(&o, tga_sum::Sizes::of("")).photos, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A run stopped before Gemma stitched: the next one hears nothing again,
    /// and with no Gemma to be had keeps the plain version.
    #[test]
    fn a_recording_heard_by_a_stopped_run_is_not_heard_again() {
        let dir = synthetic("speech");
        std::fs::write(
            dir.join("result.json"),
            r#"{"name": "Scratch", "type": "private_supergroup", "id": 1, "messages": [
 {"id": 1, "type": "message", "date": "2025-01-04T09:00:00", "date_unixtime": "1735977600",
  "from": "Ana", "from_id": "user1", "file": "a.ogg", "media_type": "voice_message",
  "text": "", "text_entities": []}
]}"#,
        )
        .unwrap();
        std::fs::write(dir.join("a.ogg"), b"ogg").unwrap();
        let chat = Chat::open(&dir, None).unwrap();
        let mut rows = chat.rows(day("2025-01-04"), day("2025-01-04"), None);
        let gone = dir.join("no-python.exe");
        let whisper = tga_sum::speech::Whisper {
            python: gone.clone(),
            model: gone,
            serbian: None,
            voices: None,
        };
        let key = Readings::key(&whisper.setup(), &chat.recordings(&rows)[0].1);
        let mut kept = speech_at(&chat.home);
        kept.put(
            unstitched(&key),
            Heard {
                lines: vec![(0.0, "sutra u podne".into())],
                alt: "sutra u podne.".into(),
            }
            .to_json(),
        );
        kept.save();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let server = Server {
            port,
            launch: None,
            photos: true,
            ocr: None,
            whisper: Some(whisper),
            revision: None,
            links: false,
        };
        let said = std::cell::RefCell::new(Vec::new());
        let never = AtomicBool::new(false);
        let unheard = read_speech(&chat, &mut rows, &server, &Keeper::new(), &never, &|s| {
            said.borrow_mut().push(s)
        })
        .unwrap();
        assert_eq!(unheard, 0);
        assert_eq!(rows[0].speech_text, "sutra u podne");
        let said = said.into_inner();
        assert!(!said.iter().any(|s| s.contains("Whisper")), "{said:?}");
        let kept = speech_at(&chat.home);
        assert_eq!(kept.get(&key), Some("sutra u podne"));
        assert_eq!(kept.get(&unstitched(&key)), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_link_fetched_before_fills_its_line_and_nothing_is_fetched_again() {
        let dir = synthetic("links");
        let chat = Chat::open(&dir, None).unwrap();
        let mut rows = chat.rows(day("2025-01-02"), day("2025-01-02"), None);
        let links = chat.links(&rows);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].0, 1);
        assert_eq!(links[0].1[0].url, "https://example.com");

        let mut pages = pages_at(&chat.home);
        assert_eq!(kept_pages(&pages, &mut rows, &links).len(), 1);
        pages.put(tga_links::Card {
            link: "https://example.com".into(),
            status: tga_links::Status::Read,
            title: "Example Domain".into(),
            text: "This domain is for use in examples.".into(),
            ..Default::default()
        });
        pages.save();
        // Everything is kept, so this asks nothing of the network.
        let never = AtomicBool::new(false);
        read_links(&chat, &mut rows, Lang::English, &never, &|_| {}).unwrap();
        assert_eq!(rows[1].pages.len(), 1);
        assert_eq!(rows[1].pages[0].title, "Example Domain");
        assert!(rows[0].pages.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_summary_cut_at_its_limit_says_so_above_the_text() {
        let dir = synthetic("cut");
        let chat = Chat::open(&dir, None).unwrap();
        let options = Options {
            from: day("2025-01-02"),
            to: day("2025-01-02"),
            length: Length::Short,
            lang: Lang::English,
            by_topic: false,
            topic: None,
            after: None,
        };
        let mut summary = Summary {
            sections: vec![tga_sum::Section {
                heading: None,
                text: "It was decided".into(),
            }],
            messages: 2,
            model: "gemma-test.gguf".into(),
            lang: Lang::English,
            ..Default::default()
        };
        let whole = document(
            chat.title(),
            &chat.topics(),
            &options,
            &summary,
            "2025-01-05 10:00",
        );
        assert!(!whole.contains("length limit"), "{whole}");
        summary.cut = true;
        let cut = document(
            chat.title(),
            &chat.topics(),
            &options,
            &summary,
            "2025-01-05 10:00",
        );
        assert!(
            cut.contains("> The model reached its length limit, so this summary stops where the limit fell.\n\nIt was decided\n"),
            "{cut}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_topic_name_becomes_a_safe_filename() {
        assert_eq!(
            slug("Mediji / PR & Društvene mreže"),
            "mediji-pr-društvene-mreže"
        );
        assert_eq!(slug("///"), "topic");
    }
}
