//! The whole pipeline against a stand-in llama-server: a `TcpListener` on
//! loopback that answers `/health`, `/props`, `/tokenize` and chat
//! completions — streamed in chunks, as the real one does — with canned text
//! built from the ids it was sent. No GPU, no model, no chat.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::NaiveDate;
use serde_json::{json, Value};
use tga_notes::Row;
use tga_sum::ocr::{read_all, Photo};
use tga_sum::{
    answer, ground, summarise, Cache, Client, Error, Event, Lang, Length, Request, Turn,
};

/// An id no message has. Every canned answer cites it, so every test also
/// checks that it never reaches the summary.
const STRANGER: i64 = 999_999;

#[derive(Default)]
struct Script {
    n_ctx: usize,
    /// Answer this many notes calls with something that is not JSON first.
    garbage: AtomicUsize,
    /// A question's pick chooses no note.
    pick_none: AtomicBool,
    /// How a streamed answer ends: one of the `END_*` below.
    ending: AtomicUsize,
    /// A notes call is answered `{"notes": []}`.
    empty_notes: AtomicBool,
    /// Refuse this many notes calls with `refuse_status` first.
    refusals: AtomicUsize,
    refuse_status: AtomicUsize,
    /// A streamed answer also cites the message after the first id it was
    /// sent: in the range, but in no note.
    beside: AtomicBool,
    /// A notes answer opens with a story this many characters long.
    story: AtomicUsize,
    /// Every chat request, as sent.
    seen: Mutex<Vec<Value>>,
}

/// `finish_reason: "stop"`, `[DONE]` and the closing chunk, as llama-server
/// ends a stream.
const END_WHOLE: usize = 0;
/// The socket closed after a few chunks: the server killed mid-answer.
const END_KILLED: usize = 1;
/// `finish_reason: "length"`: the answer hit its `max_tokens`.
const END_LENGTH: usize = 2;
/// The closing chunk with neither a `finish_reason` nor `[DONE]` before it.
const END_UNSAID: usize = 3;

struct Fake {
    port: u16,
    script: Arc<Script>,
}

impl Fake {
    fn start(n_ctx: usize) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = Arc::new(Script {
            n_ctx,
            ..Default::default()
        });
        let s = script.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let s = s.clone();
                std::thread::spawn(move || serve(conn, &s));
            }
        });
        Fake { port, script }
    }

    fn client(&self) -> Client {
        Client::new(self.port)
    }

    fn chats(&self) -> Vec<Value> {
        self.script.seen.lock().unwrap().clone()
    }

    fn notes_calls(&self) -> usize {
        self.chats()
            .iter()
            .filter(|b| b.get("response_format").is_some())
            .count()
    }
}

fn serve(conn: TcpStream, s: &Script) {
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        if h.trim().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut out = conn;
    match path.as_str() {
        "/health" => plain(&mut out, &json!({"status": "ok"})),
        "/props" => plain(
            &mut out,
            &json!({"model_path": "J:\\models\\gemma-test.gguf",
                     "default_generation_settings": {"n_ctx": s.n_ctx}}),
        ),
        "/tokenize" => {
            let n = body["content"].as_str().unwrap_or("").len().div_ceil(4);
            plain(&mut out, &json!({"tokens": vec![0; n]}))
        }
        "/v1/chat/completions"
            if body
                .pointer("/messages/0/content")
                .is_some_and(Value::is_array) =>
        {
            // An image to read, as ReVision's OCR is asked: a loop to cut and
            // a Russian letter to make Serbian.
            s.seen.lock().unwrap().push(body.clone());
            plain(
                &mut out,
                &json!({"choices": [{"message": {"content":
                    "ПЛАКАТ: ЛЬУДИ ИСПРЕД РЕКТОРАТА\nu petak u podne u podne u podne u podne"}}]}),
            );
        }
        "/v1/chat/completions" => {
            s.seen.lock().unwrap().push(body.clone());
            // Every message of the conversation: a question's days are in
            // its system prompt.
            let all: String = body["messages"]
                .as_array()
                .map(|m| {
                    m.iter()
                        .filter_map(|x| x["content"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let ids = ids_in(&all);
            if body.pointer("/response_format/json_schema/name") == Some(&json!("picked")) {
                // The first note, and one that does not exist.
                let picked = if s.pick_none.load(Ordering::SeqCst) {
                    json!({"notes": []})
                } else {
                    json!({"notes": [1, 999]})
                };
                plain(
                    &mut out,
                    &json!({"choices": [{"message": {"content": picked.to_string()}}]}),
                );
            } else if body.get("response_format").is_some() {
                if s.refusals
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    let status = s.refuse_status.load(Ordering::SeqCst);
                    let said = json!({"error": {"code": status,
                        "message": "the request exceeds the available context size"}})
                    .to_string();
                    let _ = write!(
                        out,
                        "HTTP/1.1 {status} Refused\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{said}",
                        said.len()
                    );
                    return;
                }
                let content = if s
                    .garbage
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    "{\"notes\": [ {\"day\": \"2024-1".to_string()
                } else if s.empty_notes.load(Ordering::SeqCst) {
                    json!({"notes": []}).to_string()
                } else {
                    let mut v = json!({"notes": [{"day": "2024-12-02", "weight": "major",
                                      "what": "Something was decided.",
                                      "ids": [ids[0], STRANGER]}]});
                    let story = s.story.load(Ordering::SeqCst);
                    if story > 0 {
                        v["story"] = json!("s".repeat(story));
                    }
                    v.to_string()
                };
                plain(
                    &mut out,
                    &json!({"choices": [{"message": {"content": content}}],
                            "timings": {"prompt_n": 100, "predicted_n": 20,
                                        "prompt_per_second": 1000.0, "predicted_per_second": 50.0}}),
                );
            } else if all.starts_with("You explain a document") {
                // A document's call has no message ids to cite.
                let text = format!("\nA motion.\n\n1. Item one [#{STRANGER}].\n2. Item two.");
                streamed(&mut out, &text, s.ending.load(Ordering::SeqCst));
            } else {
                let mut text = format!("\nIt was decided [#{}] and denied [#{STRANGER}].", ids[0]);
                if s.beside.load(Ordering::SeqCst) {
                    text.push_str(&format!(" Also [#{}].", ids[0] + 1));
                }
                streamed(&mut out, &text, s.ending.load(Ordering::SeqCst));
            }
        }
        _ => {
            let _ = out.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        }
    }
}

/// Every `#123` in the text, in order — a message line's id or a note's.
fn ids_in(text: &str) -> Vec<i64> {
    let mut out = Vec::new();
    for (i, _) in text.match_indices('#') {
        let digits: String = text[i + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(id) = digits.parse() {
            out.push(id);
        }
    }
    out
}

fn plain(out: &mut TcpStream, v: &Value) {
    let body = v.to_string();
    let _ = write!(
        out,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

/// The text as server-sent events, three characters a chunk, so citations
/// arrive cut in half, ended as `ending` says.
fn streamed(out: &mut TcpStream, text: &str, ending: usize) {
    let _ = out.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
    );
    let chars: Vec<char> = text.chars().collect();
    let mut events: Vec<String> = chars
        .chunks(3)
        .map(|c| {
            let piece: String = c.iter().collect();
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"content": piece}}]})
            )
        })
        .collect();
    if ending == END_KILLED {
        events.truncate(3);
    } else if ending != END_UNSAID {
        let reason = if ending == END_LENGTH {
            "length"
        } else {
            "stop"
        };
        events.push(format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {}, "finish_reason": reason}],
                   "timings": {"prompt_n": 500, "predicted_n": 40,
                               "prompt_per_second": 2000.0, "predicted_per_second": 60.0}})
        ));
        events.push("data: [DONE]\n\n".into());
    }
    for e in events {
        let _ = write!(out, "{:x}\r\n{e}\r\n", e.len());
        let _ = out.flush();
    }
    if ending == END_KILLED {
        // Gone between two chunks, with no closing one.
        let _ = out.shutdown(std::net::Shutdown::Both);
        return;
    }
    let _ = out.write_all(b"0\r\n\r\n");
}

/// `per_day` messages on each of `days` days from 2024-12-01, in two topics.
fn chat(days: u32, per_day: i64) -> Vec<Row> {
    let mut rows = Vec::new();
    for d in 0..days {
        for i in 0..per_day {
            let id = 1000 + d as i64 * 100 + i;
            rows.push(Row {
                id,
                t: format!("2024-12-{:02} {:02}:{:02}", d + 1, 8 + i / 60, i % 60),
                topic: (i % 2) as usize,
                who: format!("Person {}", i % 5),
                text: format!("PRIVATE-TEXT message {id} about the plan for the week"),
                ..Default::default()
            });
        }
    }
    rows
}

fn topics() -> Vec<String> {
    vec!["General".into(), "Media".into()]
}

fn request<'a>(
    rows: &'a [Row],
    topics: &'a [String],
    length: Length,
    by_topic: bool,
) -> Request<'a> {
    Request {
        chat: "Group",
        rows,
        topics,
        forum: true,
        by_topic,
        length,
        lang: Lang::English,
        from: NaiveDate::from_ymd_opt(2024, 12, 1).unwrap(),
        to: NaiveDate::from_ymd_opt(2024, 12, 31).unwrap(),
        words: &[],
    }
}

fn run(fake: &Fake, req: &Request, cache: &Cache) -> (Result<tga_sum::Summary, Error>, Vec<Event>) {
    let mut events = Vec::new();
    let never = AtomicBool::new(false);
    let out = summarise(&fake.client(), req, cache, &never, &mut |e| events.push(e));
    (out, events)
}

fn streamed_text(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_range_that_fits_is_one_streamed_call_and_a_stranger_is_never_cited() {
    let fake = Fake::start(32_768);
    let rows = chat(2, 10);
    let topics = topics();
    let (out, events) = run(
        &fake,
        &request(&rows, &topics, Length::Detailed, false),
        &Cache::none(),
    );
    let s = out.unwrap();
    assert_eq!(s.parts, 0);
    assert_eq!(fake.notes_calls(), 0);
    assert_eq!(fake.chats().len(), 1);
    assert_eq!(s.sections.len(), 1);
    assert_eq!(s.sections[0].text, "It was decided [#1000] and denied.");
    assert_eq!(
        streamed_text(&events),
        s.sections[0].text,
        "the stream is the text"
    );
    assert_eq!(s.model, "gemma-test.gguf");
    // Mixed topics: each line names its topic.
    let user = fake.chats()[0]
        .pointer("/messages/1/content")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    assert!(user.contains("#1000 08:00 [General] Person 0: "), "{user}");
    assert!(user.contains("== 2024-12-02 Mon =="));
}

#[test]
fn a_range_that_does_not_fit_goes_through_notes_and_the_cache_saves_a_rerun() {
    let fake = Fake::start(6_000);
    let rows = chat(6, 40);
    let topics = topics();
    let dir = std::env::temp_dir().join(format!("tga-sum-fake-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache = Cache::at(&dir);
    let req = request(&rows, &topics, Length::Sections, false);

    let (out, events) = run(&fake, &req, &cache);
    let s = out.unwrap();
    assert!(s.parts > 1, "{} parts", s.parts);
    assert_eq!(fake.notes_calls(), s.parts);
    assert_eq!(s.failed, 0);
    let parts_done = events
        .iter()
        .filter(|e| matches!(e, Event::Part { cached: false, .. }))
        .count();
    assert_eq!(parts_done, s.parts);
    // The final call read notes, and only real ids reached them.
    let last = fake.chats().last().unwrap().clone();
    let notes = last
        .pointer("/messages/1/content")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(notes.starts_with("Notes:"), "{notes}");
    assert!(!notes.contains(&STRANGER.to_string()));
    assert!(!s.sections[0].text.contains(&STRANGER.to_string()));

    // The same range again: every part from the cache, one call in all.
    let before = fake.chats().len();
    let (again, events) = run(&fake, &req, &cache);
    assert_eq!(again.unwrap().sections, s.sections);
    assert_eq!(fake.chats().len(), before + 1);
    assert!(events
        .iter()
        .all(|e| !matches!(e, Event::Part { cached: false, .. })));
    let _ = std::fs::remove_dir_all(dir);
}

/// A range of hundreds of parts, each with a story: whatever is left out,
/// the final call fits the context and still has facts to cite.
#[test]
fn hundreds_of_stories_leave_room_for_the_facts() {
    let fake = Fake::start(6_000);
    fake.script.story.store(600, Ordering::SeqCst);
    let mut rows = chat(31, 30);
    for r in &mut rows {
        r.text = format!("PRIVATE-TEXT {}", "x".repeat(1_400));
    }
    let topics = topics();
    let req = request(&rows, &topics, Length::Detailed, false);
    let (out, events) = run(&fake, &req, &Cache::none());
    let s = out.unwrap();
    assert!(s.parts > 200, "{} parts", s.parts);
    assert!(s.sections[0].text.contains("[#1"), "{}", s.sections[0].text);
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Say(s) if s.contains("stories do not fit: kept"))));

    let calls = fake.chats();
    let last = calls.last().unwrap();
    let content = |at: usize| last["messages"][at]["content"].as_str().unwrap();
    let size = (content(0).len() + content(1).len()).div_ceil(4);
    let answer = last["max_tokens"].as_u64().unwrap() as usize;
    assert!(size + answer <= 6_000, "{size} + {answer}");
    let count = |weight: &str| content(1).matches(weight).count();
    assert!(count("[story]") > 0 && count("[major]") > 0);

    // A question about the same days rests on the same notes; its prompt and
    // the conversation need a bigger context.
    let fake = Fake::start(12_000);
    fake.script.story.store(600, Ordering::SeqCst);
    let never = AtomicBool::new(false);
    let g = ground(&fake.client(), &req, &Cache::none(), &never, &mut |_| {});
    let g = g.unwrap();
    assert!(g.notes && g.listed.iter().any(|n| !n.ids.is_empty()));
}

#[test]
fn over_notes_only_the_ids_the_notes_carry_may_be_cited() {
    // Messages read whole: the message beside the first was given, so stays.
    let fake = Fake::start(32_768);
    fake.script.beside.store(true, Ordering::SeqCst);
    let rows = chat(2, 10);
    let topics = topics();
    let req = request(&rows, &topics, Length::Detailed, false);
    let (out, _) = run(&fake, &req, &Cache::none());
    assert_eq!(
        out.unwrap().sections[0].text,
        "It was decided [#1000] and denied. Also [#1001]."
    );

    // Through notes it is in the range but in no note: the model was never
    // shown it, so it is dropped.
    let fake = Fake::start(6_000);
    fake.script.beside.store(true, Ordering::SeqCst);
    let rows = chat(6, 40);
    let req = request(&rows, &topics, Length::Detailed, false);
    let (out, _) = run(&fake, &req, &Cache::none());
    let s = out.unwrap();
    assert!(s.parts > 1, "{} parts", s.parts);
    assert_eq!(
        s.sections[0].text,
        "It was decided [#1000] and denied. Also."
    );
}

#[test]
fn each_document_is_explained_in_a_call_of_its_own_under_one_heading() {
    let fake = Fake::start(32_768);
    let mut rows = chat(2, 10);
    let doc = |name: &str, text: &str| {
        Some(tga_notes::Attachment {
            name: name.into(),
            text: text.into(),
            ..Default::default()
        })
    };
    rows[3].doc = doc("Dnevni red.docx", "1. Usvajanje zapisnika\n2. Izbor odbora");
    // The same file again, and one whose text could not be read.
    rows[12].doc = doc(
        "Dnevni red (1).docx",
        "1. Usvajanje zapisnika\n2. Izbor odbora",
    );
    rows[15].doc = doc("Sken.pdf", "");
    let topics = topics();
    let dir = std::env::temp_dir().join(format!("tga-sum-docs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache = Cache::at(&dir);
    let req = request(&rows, &topics, Length::Detailed, false);

    let (out, events) = run(&fake, &req, &cache);
    let s = out.unwrap();
    assert_eq!(s.sections.len(), 2);
    let docs = &s.sections[1];
    assert_eq!(docs.heading.as_deref(), Some("Documents"));
    assert_eq!(
        docs.text,
        "### Dnevni red.docx\n\n*Person 3, 2024-12-01, Media* [#1003]\n\n\
         A motion.\n\n1. Item one.\n2. Item two.\n\n*Text not read:* Sken.pdf."
    );
    assert!(events.contains(&Event::Section(Some("Documents".into()))));
    // The summary, then one call for the document: the duplicate is not
    // asked about, and the document's text is what it read.
    let calls = fake.chats();
    assert_eq!(calls.len(), 2);
    let user = calls[1]["messages"][1]["content"].as_str().unwrap();
    assert!(user.starts_with("Document \"Dnevni red.docx\""), "{user}");
    assert!(user.ends_with("Text:\n\n1. Usvajanje zapisnika\n2. Izbor odbora"));
    assert!(s.body().contains("## Documents\n\n### Dnevni red.docx"));

    // Again: the explanation comes from the cache.
    let (again, _) = run(&fake, &req, &cache);
    assert_eq!(again.unwrap().sections, s.sections);
    assert_eq!(fake.chats().len(), 3);

    // A catch-up's brief stays a few lines.
    let (brief, _) = run(
        &fake,
        &request(&rows, &topics, Length::Brief, false),
        &cache,
    );
    assert_eq!(brief.unwrap().sections.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_notes_answer_that_is_not_json_is_asked_again() {
    let fake = Fake::start(6_000);
    fake.script.garbage.store(2, Ordering::SeqCst);
    let rows = chat(6, 40);
    let topics = topics();
    let (out, _) = run(
        &fake,
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
    );
    let s = out.unwrap();
    assert_eq!(s.failed, 0);
    assert_eq!(fake.notes_calls(), s.parts + 2);
}

#[test]
fn a_part_that_never_answers_is_counted_and_left_out() {
    let fake = Fake::start(6_000);
    // Three bad answers: the first part's every try.
    fake.script.garbage.store(3, Ordering::SeqCst);
    let rows = chat(6, 40);
    let topics = topics();
    let (out, _) = run(
        &fake,
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
    );
    assert_eq!(out.unwrap().failed, 1);
}

#[test]
fn a_server_gone_mid_answer_is_an_error_not_a_short_summary() {
    let fake = Fake::start(32_768);
    let rows = chat(2, 10);
    let topics = topics();
    let req = request(&rows, &topics, Length::Detailed, false);
    for ending in [END_KILLED, END_UNSAID] {
        fake.script.ending.store(ending, Ordering::SeqCst);
        let (out, events) = run(&fake, &req, &Cache::none());
        assert!(out.is_err(), "ending {ending}: {out:?}");
        assert!(
            !events.iter().any(|e| matches!(e, Event::Written(_))),
            "ending {ending}: nothing was finished"
        );
    }
    // The same server answering whole again: the same request is a summary.
    fake.script.ending.store(END_WHOLE, Ordering::SeqCst);
    let (out, _) = run(&fake, &req, &Cache::none());
    assert!(!out.unwrap().cut);
}

#[test]
fn an_answer_stopped_at_its_length_limit_is_kept_and_said() {
    let fake = Fake::start(32_768);
    fake.script.ending.store(END_LENGTH, Ordering::SeqCst);
    let rows = chat(2, 10);
    let topics = topics();
    let (out, events) = run(
        &fake,
        &request(&rows, &topics, Length::Detailed, false),
        &Cache::none(),
    );
    let s = out.unwrap();
    assert!(s.cut);
    assert_eq!(s.sections[0].text, "It was decided [#1000] and denied.");
    assert!(events.iter().any(
        |e| matches!(e, Event::Say(s) if s == "the answer reached its limit of 2500 tokens and stops there")
    ));
}

#[test]
fn a_range_of_nothing_but_stickers_and_ok_asks_the_model_nothing() {
    let fake = Fake::start(32_768);
    let mut rows = chat(1, 6);
    for (i, r) in rows.iter_mut().enumerate() {
        if i % 2 == 0 {
            r.text = "haha".into();
        } else {
            r.text.clear();
            r.media = "sticker".into();
        }
    }
    let topics = topics();
    for by_topic in [false, true] {
        let (out, _) = run(
            &fake,
            &request(&rows, &topics, Length::Detailed, by_topic),
            &Cache::none(),
        );
        match out {
            Err(Error::Bad(m)) => assert_eq!(m, "nothing was said in these days"),
            other => panic!("by topic {by_topic}: {other:?}"),
        }
    }
    let never = AtomicBool::new(false);
    let g = ground(
        &fake.client(),
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
        &never,
        &mut |_| {},
    );
    assert!(matches!(g, Err(Error::Bad(_))), "{g:?}");
    assert!(fake.chats().is_empty());
}

#[test]
fn a_busy_part_with_no_notes_is_not_kept_for_next_time() {
    let fake = Fake::start(6_000);
    fake.script.empty_notes.store(true, Ordering::SeqCst);
    let rows = chat(6, 40);
    let topics = topics();
    let dir = std::env::temp_dir().join(format!("tga-sum-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache = Cache::at(&dir);
    let req = request(&rows, &topics, Length::Short, false);

    let (out, events) = run(&fake, &req, &cache);
    assert!(out.is_err(), "no part had a note");
    assert!(events
        .iter()
        .any(|e| matches!(e, Event::Say(s) if s.contains("not kept, so a re-run asks again"))));
    let kept = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
    assert_eq!(kept, 0, "an empty answer is not the answer for good");

    // Asked again, the model has something to say, and every part is asked.
    let parts = fake.notes_calls();
    fake.script.empty_notes.store(false, Ordering::SeqCst);
    let (again, _) = run(&fake, &req, &cache);
    assert_eq!(again.unwrap().failed, 0);
    assert_eq!(fake.notes_calls(), parts * 2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_refusal_is_not_asked_again_and_its_reason_is_said() {
    let fake = Fake::start(6_000);
    fake.script.refuse_status.store(400, Ordering::SeqCst);
    fake.script.refusals.store(usize::MAX, Ordering::SeqCst);
    let rows = chat(6, 40);
    let topics = topics();
    let (out, events) = run(
        &fake,
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
    );
    let parts = events
        .iter()
        .filter(|e| matches!(e, Event::Say(s) if s.contains("the model server refused (400: the request exceeds the available context size)")))
        .count();
    assert!(parts > 1, "{events:?}");
    assert_eq!(
        fake.notes_calls(),
        parts,
        "one try a part: a 400 stays a 400"
    );
    match out {
        Err(Error::Bad(m)) => assert!(m.contains("exceeds the available context size"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_server_failure_is_tried_again_after_a_pause() {
    let fake = Fake::start(6_000);
    fake.script.refuse_status.store(503, Ordering::SeqCst);
    fake.script.refusals.store(1, Ordering::SeqCst);
    let rows = chat(6, 40);
    let topics = topics();
    let started = std::time::Instant::now();
    let (out, _) = run(
        &fake,
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
    );
    let s = out.unwrap();
    assert_eq!(s.failed, 0);
    assert_eq!(fake.notes_calls(), s.parts + 1);
    assert!(started.elapsed() >= std::time::Duration::from_secs(1));
}

#[test]
fn by_topic_writes_each_topic_and_an_overview_above_them() {
    let fake = Fake::start(32_768);
    let rows = chat(2, 10);
    let topics = topics();
    let (out, events) = run(
        &fake,
        &request(&rows, &topics, Length::Detailed, true),
        &Cache::none(),
    );
    let s = out.unwrap();
    let heads: Vec<_> = s.sections.iter().map(|x| x.heading.clone()).collect();
    assert_eq!(
        heads,
        vec![None, Some("General".into()), Some("Media".into())]
    );
    assert!(events.contains(&Event::Section(Some("Media".into()))));
    let content = |call: usize, at: usize| {
        fake.chats()[call]
            .pointer(&format!("/messages/{at}/content"))
            .unwrap()
            .as_str()
            .unwrap()
            .to_string()
    };
    // The quieter topic is written first.
    assert!(content(0, 0).contains("the topic \"Media\""));
    // A topic's lines carry no tag: its name is in the prompt instead.
    let user = content(1, 1);
    assert!(!user.contains("[General]"));
    let system = content(1, 0);
    assert!(system.contains("the topic \"General\""), "{system}");
    // Read whole, a topic reads no other's summary.
    assert!(!user.contains("Elsewhere in the group"));
    // The overview cites nothing.
    assert!(!s.sections[0].text.contains("[#"));
}

#[test]
fn a_topic_read_from_notes_reads_the_quieter_topics_summaries_first() {
    let fake = Fake::start(6_000);
    // Each topic too big for one call.
    let rows = chat(12, 40);
    let topics = topics();
    let (out, _) = run(
        &fake,
        &request(&rows, &topics, Length::Detailed, true),
        &Cache::none(),
    );
    out.unwrap();
    let finals: Vec<String> = fake
        .chats()
        .iter()
        .filter(|c| c.get("response_format").is_none())
        .filter_map(|c| Some(c.pointer("/messages/1/content")?.as_str()?.to_string()))
        .filter(|u| u.contains("Notes:"))
        .collect();
    assert!(finals.len() >= 2, "both topics from notes");
    assert!(
        !finals[0].contains("Elsewhere in the group"),
        "the first reads none"
    );
    let (context, own) = finals[1].split_once("\n---\n").expect("context first");
    assert!(context.starts_with("Elsewhere in the group") && context.contains("### "));
    assert!(!context.contains("[#"), "its citations are taken out");
    assert!(own.trim_start().starts_with("Notes:"));
}

#[test]
fn the_narration_never_carries_a_message() {
    let fake = Fake::start(6_000);
    let rows = chat(6, 40);
    let topics = topics();
    let (out, events) = run(
        &fake,
        &request(&rows, &topics, Length::Detailed, true),
        &Cache::none(),
    );
    out.unwrap();
    let said: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            Event::Say(s) => Some(s),
            _ => None,
        })
        .collect();
    assert!(!said.is_empty());
    for s in said {
        assert!(!s.contains("PRIVATE-TEXT") && !s.contains("Person"), "{s}");
    }
}

#[test]
fn stop_ends_a_run_mid_stream() {
    let fake = Fake::start(32_768);
    let rows = chat(1, 5);
    let topics = topics();
    let cancel = AtomicBool::new(false);
    let mut pieces = 0;
    let out = summarise(
        &fake.client(),
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
        &cancel,
        &mut |e| {
            if matches!(e, Event::Text(_)) {
                pieces += 1;
                cancel.store(true, Ordering::Relaxed);
            }
        },
    );
    assert!(matches!(out, Err(Error::Cancelled)), "{out:?}");
    assert_eq!(pieces, 1);
}

#[test]
fn no_server_is_said_plainly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let rows = chat(1, 5);
    let topics = topics();
    let never = AtomicBool::new(false);
    let out = summarise(
        &Client::new(port),
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
        &never,
        &mut |_| {},
    );
    assert!(
        matches!(out, Err(Error::NoServer(p)) if p == port),
        "{out:?}"
    );
}

#[test]
fn photos_are_read_as_revisions_ocr_asks_and_cleaned() {
    let fake = Fake::start(32_768);
    let jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 1, 2, 3];
    let mut photos: Vec<Photo> = (0..9)
        .map(|i| Photo {
            key: format!("p{i}"),
            bytes: jpeg.clone(),
        })
        .collect();
    photos.push(Photo {
        key: "webp".into(),
        bytes: b"RIFF\0\0\0\0WEBPVP8 ".to_vec(),
    });
    let never = AtomicBool::new(false);
    let read = read_all(&fake.client(), photos, &never).unwrap();

    assert_eq!(read.len(), 10);
    assert_eq!(
        read["p0"],
        "ПЛАКАТ: ЉУДИ ИСПРЕД РЕКТОРАТА u petak u podne u podne"
    );
    // What the server cannot decode is not sent, and reads as no text.
    assert_eq!(read["webp"], "");
    let sent = fake.chats();
    assert_eq!(sent.len(), 9);
    for body in sent {
        assert_eq!(body["temperature"], 0);
        assert_eq!(
            body.pointer("/messages/0/content/1/text"),
            Some(&json!("OCR:"))
        );
        let url = body
            .pointer("/messages/0/content/0/image_url/url")
            .and_then(Value::as_str)
            .unwrap();
        assert!(url.starts_with("data:image/jpeg;base64,/9j/"), "{url}");
    }
}

#[test]
fn a_question_is_answered_from_the_days_with_the_conversation_and_checked_citations() {
    let fake = Fake::start(32_768);
    let rows = chat(2, 6);
    let topics = topics();
    let never = AtomicBool::new(false);
    let req = request(&rows, &topics, Length::Short, true);
    let g = ground(&fake.client(), &req, &Cache::none(), &never, &mut |_| {}).unwrap();
    // Small enough to read whole, and never split by topic.
    assert!(!g.notes);
    assert_eq!(g.messages, rows.len());
    assert_eq!(fake.chats().len(), 0, "reading the days asked nothing yet");

    let history = vec![Turn {
        question: "Earlier?".into(),
        answer: "Earlier answer.".into(),
    }];
    let mut streamed = String::new();
    let a = answer(
        &fake.client(),
        &req,
        &g,
        &history,
        "Who decided?",
        &never,
        &mut |e| {
            if let Event::Text(t) = e {
                streamed.push_str(&t);
            }
        },
    )
    .unwrap();
    assert_eq!(a, streamed.trim());
    assert!(a.contains(&format!("[#{}]", rows[0].id)), "{a}");
    assert!(!a.contains(&STRANGER.to_string()), "{a}");

    let sent = fake.chats();
    let messages = sent[0]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4, "system, the earlier turn, the question");
    assert_eq!(messages[1]["content"], "Earlier?");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[3]["content"], "Who decided?");
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.contains(&format!("#{} ", rows[0].id)), "{system}");
}

/// Ground a month too long to read whole, so a question goes through notes.
fn ground_on_notes(fake: &Fake, rows: &[Row], topics: &[String]) -> tga_sum::Grounding {
    let never = AtomicBool::new(false);
    let req = request(rows, topics, Length::Short, false);
    let g = ground(&fake.client(), &req, &Cache::none(), &never, &mut |_| {}).unwrap();
    assert!(g.notes, "{} messages were read whole", rows.len());
    assert!(!g.listed.is_empty() && !g.days.is_empty());
    g
}

fn ask(
    fake: &Fake,
    rows: &[Row],
    topics: &[String],
    g: &tga_sum::Grounding,
) -> (String, Vec<Event>) {
    let never = AtomicBool::new(false);
    let req = request(rows, topics, Length::Short, false);
    let mut events = Vec::new();
    let a = answer(
        &fake.client(),
        &req,
        g,
        &[],
        "Who was for it?",
        &never,
        &mut |e| events.push(e),
    )
    .unwrap();
    (a, events)
}

#[test]
fn a_question_over_notes_reads_the_messages_behind_the_notes_it_picks() {
    let fake = Fake::start(12_000);
    let mut rows = chat(20, 40);
    // A message far from the first note's that it answers: read too.
    rows[2].re = Some(rows[500].id);
    let topics = topics();
    let g = ground_on_notes(&fake, &rows, &topics);
    let before = fake.chats().len();

    let (a, events) = ask(&fake, &rows, &topics, &g);
    let sent = fake.chats();
    assert_eq!(sent.len(), before + 2, "a pick, then the answer");
    let pick = &sent[before];
    let user = pick
        .pointer("/messages/1/content")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(user.starts_with("Notes:\n\n1. 2024-12-"), "{user}");
    assert!(user.ends_with("Newest question: Who was for it?"), "{user}");

    // The first note rests on #1000: it and three either side are read, the
    // message one of them answers, and nothing else.
    let system = sent[before + 1]
        .pointer("/messages/0/content")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(system.contains("Notes, for orientation:"), "{system}");
    for id in [1000, 1001, 1002, 1003, rows[500].id] {
        assert!(system.contains(&format!("\n#{id} ")), "#{id}: {system}");
    }
    assert!(!system.contains("\n#1004 "), "{system}");
    assert!(system.contains("\n…\n"), "{system}");
    assert!(a.contains("[#1000]"), "{a}");
    assert!(!a.contains(&STRANGER.to_string()), "{a}");
    assert!(events.iter().any(
        |e| matches!(e, Event::Say(s) if s.starts_with("Looking up the messages behind 1 notes"))
    ));
}

#[test]
fn a_question_whose_pick_finds_nothing_is_answered_from_every_note() {
    let fake = Fake::start(12_000);
    fake.script.pick_none.store(true, Ordering::SeqCst);
    // It also cites the message beside the first note's: in the range, but
    // in no note.
    fake.script.beside.store(true, Ordering::SeqCst);
    let rows = chat(20, 40);
    let topics = topics();
    let g = ground_on_notes(&fake, &rows, &topics);
    let (a, _) = ask(&fake, &rows, &topics, &g);
    let system = fake.chats().last().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        system.contains(&format!("Notes:\n\n{}", g.text)),
        "{system}"
    );
    assert!(!system.contains("\n#1001 "), "{system}");
    assert!(a.contains("[#1000]"), "{a}");
    assert!(!a.contains("#1001"), "{a}");
}

#[test]
fn a_photos_text_reaches_the_model_in_its_line() {
    let fake = Fake::start(32_768);
    let mut rows = chat(1, 6);
    rows[2].media = "photo".into();
    rows[2].photo_text = "Protest ispred Rektorata u petak u podne".into();
    let topics = topics();
    let never = AtomicBool::new(false);
    summarise(
        &fake.client(),
        &request(&rows, &topics, Length::Short, false),
        &Cache::none(),
        &never,
        &mut |_| {},
    )
    .unwrap();
    let user = fake.chats()[0]
        .pointer("/messages/1/content")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert!(
        user.contains("[photo with text: Protest ispred Rektorata u petak u podne]"),
        "{user}"
    );
}
