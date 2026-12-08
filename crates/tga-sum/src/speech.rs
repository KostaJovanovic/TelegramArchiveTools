//! Speech in voice messages and videos, written down the way ReVision does.
//!
//! The account holder's choice (2026-11-27): ReVision's own tools, not a
//! second set. Found from the models folder, which is ReVision's:
//!
//! - `whisper-large-v3` tells the language and writes the speech down, in
//!   ReVision's `<data>\tools\whisper-venv` (it has the CUDA libraries);
//! - `whisper-large-v3-sr`, when there, writes Serbian speech down again —
//!   a Whisper trained further on Serbian — and Gemma stitches the two
//!   versions ([`stitch`], ReVision's `prompts/speech_merge.md`);
//! - `pyannote-community-1`, in `<data>\tools\diarize-venv`, says who speaks
//!   when, so a change of voice starts a line `S1: `, `S2: ` ([`label`]).
//!
//! The runners are ReVision's `lib/whisper_run.py` and `lib/diarize_run.py`
//! (0419dc7, 2026-11-05), carried here unchanged and written out for the run:
//! only ReVision's environments are needed, not its source.
//!
//! The card holds one model, so the caller frees it first (`tga-run`), as for
//! the OCR. One process each reads every file, one at a time: loading a
//! model is ~15 s.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

use crate::{Client, Error};

/// ReVision's `lib/whisper_run.py`.
pub const RUNNER: &str = include_str!("whisper_run.py");
/// ReVision's `lib/diarize_run.py`.
pub const VOICES_RUNNER: &str = include_str!("diarize_run.py");

/// The model a transcript is kept under. The setup is in the name, so a
/// transcript made with less (no Serbian pass, no speakers) is made again
/// once the rest is installed.
pub const MODEL: &str = "whisper-large-v3";
const SERBIAN_MODEL: &str = "whisper-large-v3-sr";
const VOICES_MODEL: &str = "pyannote-community-1";

/// Whisper's names for Serbian speech: it often calls it Croatian or Bosnian.
const SERBIAN: [&str; 3] = ["sr", "hr", "bs"];

/// The two versions together past this go unstitched: ReVision's
/// `MERGE_CAP`, ~7,000 tokens.
const MERGE_CAP: usize = 24_000;

/// The Telegram media kinds that carry speech.
pub const KINDS: [&str; 4] = ["voice_message", "video_message", "video_file", "audio_file"];

/// A Python environment and the model it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub python: PathBuf,
    pub model: PathBuf,
}

/// ReVision's speech tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Whisper {
    pub python: PathBuf,
    pub model: PathBuf,
    /// The Serbian Whisper, run in the same environment.
    pub serbian: Option<PathBuf>,
    /// Who speaks when.
    pub voices: Option<Tool>,
}

impl Whisper {
    /// The key a recording's transcript is kept under: what wrote it.
    pub fn setup(&self) -> String {
        let mut s = MODEL.to_string();
        if self.serbian.is_some() {
            s.push_str("+sr");
        }
        if self.voices.is_some() {
            s.push_str("+voices");
        }
        s
    }
}

/// ReVision's speech tools beside `models`, or `None` when Whisper's
/// environment or its model is not there; the Serbian Whisper and the
/// speakers are used when they are.
pub fn find(models: &Path) -> Option<Whisper> {
    let tools = models.parent()?.join("tools");
    let venv = |name: &str| tools.join(name).join("Scripts").join("python.exe");
    let model = models.join(MODEL);
    let python = venv("whisper-venv");
    if !(model.join("model.bin").is_file() && python.is_file()) {
        return None;
    }
    let serbian = Some(models.join(SERBIAN_MODEL)).filter(|m| m.join("model.bin").is_file());
    let voices = Some(Tool {
        python: venv("diarize-venv"),
        model: models.join(VOICES_MODEL),
    })
    .filter(|t| t.python.is_file() && t.model.join("config.yaml").is_file());
    Some(Whisper {
        python,
        model,
        serbian,
        voices,
    })
}

/// One file to write down: its key, its bytes, and the suffix it is saved
/// under (the decoder goes by the content; the suffix only helps it).
pub struct Recording {
    pub key: String,
    pub bytes: Vec<u8>,
    pub suffix: String,
}

/// One recording written down.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heard {
    /// Whisper's pieces: the second each starts at, and its text, a change of
    /// voice marked `S1: ` … when more than one speaks.
    pub lines: Vec<(f64, String)>,
    /// The Serbian Whisper's version, running text; empty when not Serbian.
    pub alt: String,
}

impl Heard {
    pub fn text(&self) -> String {
        let joined: Vec<&str> = self.lines.iter().map(|(_, t)| t.as_str()).collect();
        crate::ocr::cut_loops(&joined.join(" "))
    }
}

/// A running runner, ended when dropped.
struct Runner {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bad(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Bad(format!("{what}: {e}"))
}

impl Runner {
    fn start(python: &Path, script: &Path, args: &[&Path], what: &str) -> Result<Self, Error> {
        let mut command = Command::new(python);
        // Isolated: nothing beside the script or in the user's site is
        // imported. `-I` ignores PYTHONIOENCODING, so UTF-8 mode instead.
        command
            .args(["-I", "-X", "utf8"])
            .arg(script)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .map_err(|e| bad(what, format!("did not start: {e}")))?;
        let input = child.stdin.take().expect("piped");
        let output = BufReader::new(child.stdout.take().expect("piped"));
        let mut runner = Runner {
            child,
            input,
            output,
        };
        // `{"ready": "cuda" | "cpu"}` once the model is loaded.
        if runner.line(what)?.get("ready").is_none() {
            return Err(bad(what, "did not start"));
        }
        Ok(runner)
    }

    fn line(&mut self, what: &str) -> Result<Value, Error> {
        let mut line = String::new();
        let n = self.output.read_line(&mut line).map_err(|e| bad(what, e))?;
        if n == 0 {
            return Err(bad(what, "stopped"));
        }
        serde_json::from_str(&line).map_err(|e| bad(what, e))
    }

    fn ask(&mut self, key: &str, path: &Path, what: &str) -> Result<Value, Error> {
        let ask = json!({ "key": key, "path": path.to_string_lossy() });
        writeln!(self.input, "{ask}")
            .and_then(|()| self.input.flush())
            .map_err(|e| bad(what, e))?;
        self.line(what)
    }
}

/// Every recording written down: key → what was heard, no lines when it holds
/// no speech (silence, music, a video without sound). A file Whisper could
/// not read is left out, so it is tried again next time; so is every file
/// after a Whisper that dies, which is said, not raised. A stop ends the run
/// after the file it is on. Stitching the two Serbian versions needs Gemma,
/// so it is the caller's next step ([`stitch`]).
pub fn transcribe_all(
    whisper: &Whisper,
    items: Vec<Recording>,
    cancel: &AtomicBool,
    say: &mut dyn FnMut(String),
) -> Result<HashMap<String, Heard>, Error> {
    let mut out = HashMap::new();
    if items.is_empty() {
        return Ok(out);
    }
    let dir = std::env::temp_dir().join(format!("tgx-whisper-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| bad("Whisper", e))?;
    let result = (|| {
        let script = dir.join("whisper_run.py");
        std::fs::write(&script, RUNNER).map_err(|e| bad("Whisper", e))?;
        let mut args = vec![whisper.model.as_path()];
        args.extend(whisper.serbian.as_deref());
        let mut runner = Runner::start(&whisper.python, &script, &args, "Whisper")?;
        let mut voices = match &whisper.voices {
            Some(tool) => {
                let script = dir.join("diarize_run.py");
                std::fs::write(&script, VOICES_RUNNER).map_err(|e| bad("Speakers", e))?;
                // Without it the transcript stays as Whisper wrote it.
                match Runner::start(&tool.python, &script, &[tool.model.as_path()], "Speakers") {
                    Ok(r) => Some(r),
                    Err(e) => {
                        say(format!("Speakers not told apart: {e}"));
                        None
                    }
                }
            }
            None => None,
        };
        let total = items.len();
        for (n, item) in items.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let path = dir.join(format!("file{n}{}", item.suffix));
            if std::fs::write(&path, &item.bytes).is_err() {
                continue;
            }
            let got = runner.ask(&item.key, &path, "Whisper");
            let got = match got {
                Ok(v) if v.get("error").is_none() => v,
                Ok(_) => {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
            };
            let mut heard = heard_from(&got);
            if let (Some(v), false) = (voices.as_mut(), heard.lines.is_empty()) {
                match v.ask(&item.key, &path, "Speakers") {
                    Ok(t) if t.get("error").is_none() => {
                        let secs = got.get("secs").and_then(Value::as_f64).unwrap_or(0.0);
                        heard.lines = label(&heard.lines, &turns(&t), secs);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        say(format!("Speakers not told apart: {e}"));
                        voices = None;
                    }
                }
            }
            let _ = std::fs::remove_file(&path);
            out.insert(item.key, heard);
            say(format!("Listening: {} of {total}", n + 1));
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    // Speech is an extra, like the photos: a Whisper that will not start or
    // dies keeps what it heard and the summary goes on. Only a stop ends it.
    match result {
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(e) => {
            say(format!("Whisper stopped: {e}"));
            Ok(out)
        }
        Ok(()) => Ok(out),
    }
}

/// A runner's answer as what was heard: Serbian in Latin script, like the
/// chats.
fn heard_from(v: &Value) -> Heard {
    let lang = v.get("lang").and_then(Value::as_str).unwrap_or_default();
    let serbian = SERBIAN.contains(&lang);
    let fix = |t: &str| {
        if serbian {
            latin(t.trim())
        } else {
            t.trim().to_string()
        }
    };
    let lines = v
        .get("segs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| Some((s.get(0)?.as_f64()?, fix(s.get(1)?.as_str()?))))
        .filter(|(_, t)| !t.is_empty())
        .collect();
    Heard {
        lines,
        alt: v
            .get("alt")
            .and_then(Value::as_str)
            .map(fix)
            .unwrap_or_default(),
    }
}

fn turns(v: &Value) -> Vec<(f64, f64, i64)> {
    v.get("turns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some((
                t.get(0)?.as_f64()?,
                t.get(1)?.as_f64()?,
                t.get(2)?.as_i64()?,
            ))
        })
        .collect()
}

/// Whisper's pieces with who speaks when: a piece where another voice starts
/// begins `S1: `, `S2: ` …, numbered in the order they first speak. Unchanged
/// when only one voice speaks. ReVision's `label_speakers`.
pub fn label(pieces: &[(f64, String)], turns: &[(f64, f64, i64)], secs: f64) -> Vec<(f64, String)> {
    let mut out = Vec::with_capacity(pieces.len());
    let mut last: Option<i64> = None;
    let mut names: Vec<i64> = Vec::new();
    for (i, (t, text)) in pieces.iter().enumerate() {
        let end = pieces.get(i + 1).map_or(secs.max(*t), |p| p.0);
        // The voice that speaks the longest within the piece.
        let mut best = None;
        let mut most = 0.0;
        for &(a, b, who) in turns {
            let overlap = end.min(b) - t.max(a);
            if overlap > most {
                best = Some(who);
                most = overlap;
            }
        }
        let who = best.or(last);
        let mut text = text.clone();
        if let Some(w) = who.filter(|w| Some(*w) != last) {
            if !names.contains(&w) {
                names.push(w);
            }
            let n = names.iter().position(|x| *x == w).unwrap() + 1;
            text = format!("S{n}: {text}");
        }
        out.push((*t, text));
        last = who;
    }
    if names.len() > 1 {
        out
    } else {
        pieces.to_vec()
    }
}

/// The Serbian speech written down by both Whispers, stitched by Gemma: each
/// of the plain one's lines written again from the two versions' words
/// (ReVision's `stitch`: on 13 RGZM recordings, the best or as good as the
/// better one in 11). `None` — keep the plain one — when there is no second
/// version, the two agree, they are too long for one question, or the model
/// gave no answer.
pub fn stitch(
    client: &Client,
    heard: &Heard,
    cancel: &AtomicBool,
) -> Result<Option<Vec<(f64, String)>>, Error> {
    if heard.alt.is_empty() || heard.lines.is_empty() {
        return Ok(None);
    }
    let a: Vec<String> = heard
        .lines
        .iter()
        .enumerate()
        .map(|(i, (_, t))| format!("[{i}] {t}"))
        .collect();
    let a = a.join("\n");
    let words = |t: &str| -> Vec<String> {
        t.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let plain: Vec<String> = heard
        .lines
        .iter()
        .flat_map(|(_, t)| words(unmarked(t)))
        .collect();
    if plain == words(&heard.alt) || a.len() + heard.alt.len() > MERGE_CAP {
        return Ok(None);
    }
    let messages = json!([
        { "role": "system", "content": crate::prompt::speech_merge("Serbian") },
        { "role": "user", "content": format!("Version A, line by line:\n{a}\n\nVersion B:\n{}", heard.alt) },
    ]);
    let mut body = crate::body(messages, a.len() / 2 + 500);
    body["response_format"] = json!({
        "type": "json_schema",
        "json_schema": { "name": "lines", "strict": true, "schema": crate::prompt::speech_merge_schema() }
    });
    let crate::Answer::Got(v, _) = crate::json_answer(client, &body, cancel)? else {
        return Ok(None);
    };
    let got: HashMap<usize, String> = v
        .get("lines")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let text = x.get("text")?.as_str()?.trim();
            let line = x.get("line")?.as_u64()? as usize;
            (!text.is_empty()).then(|| (line, text.to_string()))
        })
        .collect();
    if got.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        heard
            .lines
            .iter()
            .enumerate()
            .map(|(i, (t, was))| (*t, keep_voice(was, got.get(&i).unwrap_or(was))))
            .collect(),
    ))
}

/// A line without its speaker mark.
fn unmarked(line: &str) -> &str {
    voice(line).map_or(line, |m| &line[m.len()..])
}

/// The `S12: ` a line starts with.
fn voice(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('S')?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    (digits > 0 && rest[digits..].starts_with(": ")).then(|| &line[..1 + digits + 2])
}

/// A stitched line keeps the speaker mark its line had, whatever the model
/// did with it. ReVision's `keep_voice`.
fn keep_voice(was: &str, new: &str) -> String {
    format!("{}{}", voice(was).unwrap_or(""), unmarked(new))
}

/// Serbian Cyrillic in Latin script, case kept; anything else as it is.
pub fn latin(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let lower = c.to_lowercase().next().unwrap_or(c);
        let l = match lower {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'ђ' => "đ",
            'е' => "e",
            'ж' => "ž",
            'з' => "z",
            'и' => "i",
            'ј' => "j",
            'к' => "k",
            'л' => "l",
            'љ' => "lj",
            'м' => "m",
            'н' => "n",
            'њ' => "nj",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'ћ' => "ć",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "c",
            'ч' => "č",
            'џ' => "dž",
            'ш' => "š",
            _ => {
                out.push(c);
                continue;
            }
        };
        if lower == c {
            out.push_str(l);
            continue;
        }
        // Upper case: "Љ" is "LJ" in a word in capitals, "Lj" otherwise.
        let next_upper = chars.get(i + 1).is_some_and(|n| n.is_uppercase());
        let mut it = l.chars();
        if let Some(first) = it.next() {
            out.extend(first.to_uppercase());
        }
        let rest: String = it.collect();
        if next_upper {
            out.push_str(&rest.to_uppercase());
        } else {
            out.push_str(&rest);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tools_are_found_beside_the_models_folder_and_each_extra_only_when_whole() {
        let root = std::env::temp_dir().join(format!("tga-sum-speech-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let models = root.join("models");
        let file = |p: PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        };
        file(models.join(MODEL).join("model.bin"));
        assert_eq!(find(&models), None);
        let venv = |n: &str| {
            root.join("tools")
                .join(n)
                .join("Scripts")
                .join("python.exe")
        };
        file(venv("whisper-venv"));
        let w = find(&models).unwrap();
        assert_eq!((w.serbian.clone(), w.voices.clone()), (None, None));
        assert_eq!(w.setup(), "whisper-large-v3");
        file(models.join(SERBIAN_MODEL).join("model.bin"));
        file(models.join(VOICES_MODEL).join("config.yaml"));
        assert_eq!(find(&models).unwrap().voices, None, "no environment for it");
        file(venv("diarize-venv"));
        let w = find(&models).unwrap();
        assert_eq!(w.serbian, Some(models.join(SERBIAN_MODEL)));
        assert_eq!(w.setup(), "whisper-large-v3+sr+voices");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_change_of_voice_starts_a_marked_line_and_one_voice_marks_nothing() {
        let pieces = vec![
            (0.0, "dobar dan".to_string()),
            (2.0, "zdravo".into()),
            (4.0, "kako si".into()),
        ];
        let two = [(0.0, 1.9, 7), (2.0, 3.9, 3), (4.0, 6.0, 7)];
        let got: Vec<String> = label(&pieces, &two, 6.0).into_iter().map(|p| p.1).collect();
        assert_eq!(got, ["S1: dobar dan", "S2: zdravo", "S1: kako si"]);
        assert_eq!(label(&pieces, &[(0.0, 6.0, 0)], 6.0), pieces);
    }

    #[test]
    fn a_stitched_line_keeps_its_speaker_mark() {
        assert_eq!(keep_voice("S2: a b", "a c"), "S2: a c");
        assert_eq!(keep_voice("S2: a", "S1: a"), "S2: a");
        assert_eq!(keep_voice("a", "S1: b"), "b");
        assert_eq!(unmarked("S10: x"), "x");
        assert_eq!(unmarked("Sutra"), "Sutra");
    }

    #[test]
    fn serbian_speech_reads_in_latin() {
        assert_eq!(
            latin("Љубиша и Ђорђе, ЉУБИША, џеп"),
            "Ljubiša i Đorđe, LJUBIŠA, džep"
        );
        assert_eq!(latin("Studenti, ok"), "Studenti, ok");
    }

    #[test]
    fn a_whisper_that_will_not_start_is_said_not_raised() {
        let gone = std::env::temp_dir().join("tga-sum-no-such-python.exe");
        let whisper = Whisper {
            python: gone.clone(),
            model: gone,
            serbian: None,
            voices: None,
        };
        let item = Recording {
            key: "k".into(),
            bytes: b"x".to_vec(),
            suffix: ".ogg".into(),
        };
        let mut said = Vec::new();
        let got = transcribe_all(&whisper, vec![item], &AtomicBool::new(false), &mut |s| {
            said.push(s)
        });
        assert!(got.unwrap().is_empty());
        assert!(said.iter().any(|s| s.starts_with("Whisper stopped")));
    }

    #[test]
    fn the_runners_are_revisions_protocol() {
        for r in [RUNNER, VOICES_RUNNER] {
            assert!(r.contains("say(ready=where)") && r.contains("def main()"));
        }
    }
}
