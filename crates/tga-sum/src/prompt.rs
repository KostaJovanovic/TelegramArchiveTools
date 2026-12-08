//! What the model is told.
//!
//! Three calls, three prompts: **notes** on one part (structured, so ids can be
//! checked and parts merged), the **final** text from either the messages or
//! the notes (streamed prose), and an **overview** above a by-topic summary.
//! A fourth, **merge**, condenses notes when there are too many for the final
//! call — the notes prompt pointed at notes rather than messages. Each
//! **document** read in the range is explained in a call of its own. A question
//! has **chat**, and over notes a **pick** first, which chooses the notes whose
//! messages the answer should read.
//!
//! [`VERSION`] is part of every cache key: change a prompt and bump it, or a
//! cached part answers with what the old prompt asked for.

use serde_json::{json, Value};

use crate::{Lang, Length};

pub const VERSION: u32 = 11;

/// What the lines and the notes look like, said once for every prompt.
const READING: &str = "Each line is one message: `#id HH:MM name (re #id): text`. \
`(re #id, earlier: \"name: text\")` is a reply to an older message you are not given, \
and what that message said — context for the reply, never something to cite. \
A line `== YYYY-MM-DD Day ==` starts a day. `[photo]`, `[video]` and the like mark \
attachments; `[document \"name\", dated …: text]` is a file with the text inside it; \
`[photo with text: …]` is a photo — a poster, a screenshot, a page — and the text a \
machine read off it, which may have misread a letter or two; `[speech: …]` is what \
was said in a voice message or video, as a machine heard it — a misheard word is \
possible; \
`[linked page \"title\" (site, published day): text]` is a web page the message linked \
to and what it says — what somebody shared, not what they wrote; \
`[poll \"question\": answers, N voters]` is a vote put to the group on what its \
question names — each poll its own vote, even one posted after another; what was put \
to the vote, not its result unless the counts or later messages say it; \
`(N reactions)` says how much the room reacted. A name in square brackets after the \
time is the forum topic the message was posted in. An `@name` inside the text is \
somebody's account, a person's or a channel's: \"@x objavio\" says that account posted \
something, never that a faculty or body called x decided or did it.";

/// What a `[story]` line among the notes is, for every prompt that reads notes.
const STORIES: &str = "A line `- YYYY-MM-DD [story] …` is the gist of the stretch of \
messages starting that day, in a few sentences, before that stretch's notes; it cites \
nothing, so never cite from it.";

/// Where the summary is from, for every prompt's first sentence.
pub struct About<'a> {
    pub chat: &'a str,
    /// A forum topic's name when the summary is of one topic.
    pub topic: Option<&'a str>,
    pub from: &'a str,
    pub to: &'a str,
}

impl About<'_> {
    fn of(&self) -> String {
        match self.topic {
            Some(t) => format!("the topic \"{t}\" of the Telegram group \"{}\"", self.chat),
            None => format!("the Telegram group \"{}\"", self.chat),
        }
    }

    fn span(&self) -> String {
        if self.from == self.to {
            format!("on {}", self.from)
        } else {
            format!("from {} to {}", self.from, self.to)
        }
    }
}

pub fn language(lang: Lang) -> &'static str {
    match lang {
        Lang::Serbian => {
            "Write in Serbian, Latin script, ekavian (\"dete\", \"mleko\", \"uvek\" — never \
             \"dijete\", \"mlijeko\", \"uvijek\"), whatever script or dialect the messages use. \
             Only Serbian letters: č ć đ š ž, never ł ż ę ą ś or other alphabets' letters."
        }
        Lang::English => "Write in English, whatever language the messages are in.",
        Lang::AsChat => {
            "Write in the language most of the messages are written in. If that is Serbian, \
             use Latin script, ekavian."
        }
    }
}

/// Notes on one part.
pub fn notes(about: &About, lang: Lang) -> String {
    format!(
        "You read one stretch of {of}. {READING}\n\n\
         First, `story`: 3 to 6 sentences on what this stretch was about — what people \
         were busy with, what changed, how it ended — told as a story, with names as \
         written and no ids.\n\
         Then list what happened, as notes for a summary written later. Be thorough and \
         faithful: report every real event, and invent nothing. What counts: decisions, \
         plans and deadlines, events and actions, meetings, announcements, documents \
         shared, discussions and disagreements, problems, questions left open, who took on \
         what.\n\
         - Merge many messages about one thing into ONE note. A run of jokes, \
         suggestions or reactions on one theme — even a long one with many people — is \
         ONE note saying what the theme was, what started it and what came of it; never \
         a note per message.\n\
         - A discussion, dispute or argument is ONE note from its start to its end: what \
         it was about, who held which position, and how it ended — or that it did not.\n\
         - Name who held each position, person by person, one position per sentence: \
         \"X wanted A; Y and Z were against it.\" Never \"X and others\" across people who \
         held different positions, and never put a person on a side their own messages \
         do not show.\n\
         - Keep apart things with similar names — two groups, two meetings, two \
         documents, two proposals. Say which one each note is about: by who made it, its \
         date or its name.\n\
         - A question or answer is about what was being talked about just before it — \
         the line it replies to, or the last few lines — not about something hours \
         earlier with similar words.\n\
         - Every meeting that took place is its own note, on the day it was held, with \
         what was decided.\n\
         - A decision is only what the messages show was decided: a vote or poll \
         adopted, or the people responsible agreeing to it. A proposal, request, appeal or \
         opinion is not a decision, however often it is repeated: say who proposed or \
         asked for what, and whether it was taken up. A joke or a sarcastic line is \
         not a proposal: the replies and reactions around it show which it was.\n\
         - A document shared is ONE note: who shared it, what it is, and what it decides \
         or asks for, in a sentence or two — never a note per section.\n\
         - One fact per note, in one or two sentences, concrete: names, places, numbers \
         and dates as written. Small talk, jokes and greetings are not notes unless they \
         reveal one of the above.\n\
         - `day`: the day it happened, YYYY-MM-DD, from the day lines.\n\
         - `weight`: `major` for a turning point, or a discussion or dispute many took \
         part in or that ran long — even with no decision at its end; `medium` for a \
         concrete decision, a plan with a time or place, a notable disagreement, \
         something published, and how it was received; `minor` for routine logistics. \
         Jokes, banter and \
         guessing are `minor` however many joined in, unless they led to something \
         done. Something the group agreed to do together — everyone posting the same \
         thing, a reply to what the press wrote — is at least `medium`, even when it \
         began as a joke. Many reactions on a message mean the room cared about it: \
         weigh that.\n\
         - `ids`: the most informative messages the note rests on, at most 10 — for a \
         discussion, each named person's own message stating their position. Copy each \
         id from the start of a line that itself says what the note says; never an id \
         from a line nearby.\n\
         A quiet stretch may have few notes; a busy one many.\n\
         {lang} This holds for the story and for every note{not_english}.\n\
         Output only the JSON object.",
        of = about.of(),
        lang = language(lang),
        // Notes drifted into English, the language of these instructions (2026-11-28).
        not_english = if lang == Lang::English {
            ""
        } else {
            " — these instructions are in English, the notes are not"
        },
    )
}

/// Fewer notes from many: the same shape in and out.
pub fn merge(about: &About, lang: Lang) -> String {
    format!(
        "You get notes taken from {of}, {span}, each `- day [weight] what [#ids]`. There are \
         too many to summarise at once. Merge them into fewer notes: join notes about the \
         same thing into one, keep every major note, keep medium notes that add something, \
         drop minor ones that repeat. A discussion stays one note with its positions and \
         its outcome. Never move a person from one position to another, never fold two \
         positions into one, never turn a proposal into a decision, and never join two \
         things that only have similar names. \
         Keep each note's day, weight and ids (at most 10). \
         {lang}\nOutput only the JSON object.",
        of = about.of(),
        span = about.span(),
        lang = language(lang),
    )
}

/// The headings of a [`Length::Sections`] summary.
pub fn headings(lang: Lang) -> &'static str {
    match lang {
        Lang::Serbian => {
            "`## Ključni događaji`, `## Odluke`, `## Planovi i rokovi`, `## Nesuglasice`, \
             `## Otvorena pitanja`"
        }
        Lang::English => {
            "`## Key events`, `## Decisions`, `## Plans and deadlines`, `## Disagreements`, \
             `## Open questions`"
        }
        Lang::AsChat => {
            "Key events, Decisions, Plans and deadlines, Disagreements, Open questions — each \
             translated into that language and written as a `## ` heading"
        }
    }
}

/// The summary itself. `from_notes` says whether it reads notes or messages;
/// `bullets` is the most a Brief may write.
pub fn final_text(
    about: &About,
    length: Length,
    lang: Lang,
    from_notes: bool,
    bullets: usize,
) -> String {
    let input = if from_notes {
        format!(
            "notes taken from the messages, one per line: `- YYYY-MM-DD [weight] what happened \
             [#ids]`, where the ids are the messages each note rests on. {STORIES} Tell the \
             summary the way the stories tell it, and take its facts and citations from the \
             notes"
        )
    } else {
        format!("the messages themselves. {READING}")
    };
    let cite = "After each claim, cite the messages it rests on as [#id] or [#id, #id], at \
                most three ids, taken from the input exactly — square brackets, never \
                parentheses. A claim you cannot cite, leave out.";
    // ReVision's day and week entries: what mattered most first, and a
    // discussion counts as mattering even when nothing was decided.
    let weigh = "What matters most: decisions, conflicts and long discussions — even ones \
                 that ended without a decision — actions, and anything published and how it \
                 was received. An instruction or warning to the whole group, and a message \
                 with many reactions, matter even when they are one line.";
    let shape = match length {
        Length::Short => format!(
            "Write ONE paragraph of 3 to 6 sentences: the most important things that \
             happened, told as a story. {weigh} No heading, no list, no message ids."
        ),
        Length::Detailed => format!(
            "Write 2 to 6 short paragraphs separated by a blank line, one theme per paragraph, \
             the most important first. {weigh} A discussion gets its positions and how it \
             ended. Flowing prose: no headings, no lists. {cite}"
        ),
        Length::Sections => format!(
            "Write these sections, in this order: {}. Under each heading, short bullet points \
             starting with `- `, most important first. Leave out a section that would be \
             empty. {cite}",
            headings(lang)
        ),
        // A catch-up: read by someone who was away, beside the same for other
        // chats, so the gist comes first and stands alone.
        Length::Brief => format!(
            "This is a catch-up for someone who was away. If nothing of substance happened \
             — only banter, memes, or links shared without a word on them — write only ONE \
             line in bold saying so, and stop. Otherwise first write ONE line in bold, \
             `**like this**`: what mattered most, in one sentence, with no citation. Then 2 to \
             {bullets} bullet points starting with `- `, most important first, each one concrete \
             thing: what happened or was decided, who, and how it ended or what is still \
             open. Each bullet is a different matter: never two bullets about the same \
             proposal, event or dispute — its start, the reactions, any vote and how it \
             ended all go in its one bullet. Before writing a bullet, check: does an earlier \
             bullet name the same person's proposal, the same document or the same dispute? \
             Then put it there instead. When several things happened, each of the biggest \
             gets a bullet before anything smaller, and a later matter — something from the \
             evening, after the day's main dispute — is not crowded out by more about that \
             dispute. {weigh} A poll put to the group is a matter of its own: say what it \
             asked, and its result only if the input gives it. Fewer bullets when little \
             happened. No headings. {cite}"
        ),
    };
    format!(
        "You summarise what happened in {of} {span}. You get {input}\n\n{shape}\n\
         Name people as written, and give each person's position only as the input shows \
         it; say who wrote a message by the name on its own line, never by a name nearby. \
         A nickname, abbreviation or slang word you do not know stays as written: never \
         expand or guess it. Jokes, banter, memes, greetings and birthdays are not worth \
         a point unless they led to something done. A joke or a sarcastic line is not a \
         proposal: the replies and reactions around it show which it was. Say something was decided or agreed only where the input says so; a proposal \
         or an appeal is told as who proposed or asked for what — asking for a proposal to \
         be withdrawn is not withdrawing it. Keep who did what to whom: a candidate \
         proposed to a meeting or body holds no post in it, and a group is named as the \
         input names it, never as another group. Cite for each claim the \
         messages that say it, not ones beside them. Keep apart things with similar names \
         — say which group, meeting or document \
         you mean. Mention a date only where the order matters. Only what the \
         input says: no guesses, no advice, no opening like \"in this period\". {lang}\n\
         Output only the summary.",
        of = about.of(),
        span = about.span(),
        lang = language(lang),
    )
}

/// One document, explained on its own. Among the messages a document is one
/// line in hundreds, and a summary says only that it was shared; here it is
/// the whole input.
pub fn document(about: &About, lang: Lang) -> String {
    format!(
        "You explain a document shared in {of}. You get its name, who posted it and \
         when, the message it came with, and the text inside it.\n\n\
         First write ONE paragraph of 2 to 4 sentences: what the document is, who it is \
         from or for, and what it is for or decides. It must stand on its own.\n\
         Then, after a blank line, explain thoroughly everything of substance in it, in \
         the document's own order: what it proposes, sets out, asks for or decides — \
         rules, figures, names, dates and deadlines as written. Short paragraphs, and a \
         list where the document is one.\n\
         If the document puts things to a vote or to a decision — an agenda, motions, \
         proposals, amendments, a ballot, points to accept or reject — list EVERY one of \
         them as a numbered list, in the document's order and with its own numbering, \
         each with what exactly it proposes and any options, figures or conditions it \
         gives. Never skip, merge or shorten away an item, however many there are and \
         however alike they look.\n\
         No headings, no message ids. Only what the document says: no guesses, no \
         advice, no opinion of it. If its text stops early, say so at the end. {lang}\n\
         Output only the explanation.",
        of = about.of(),
        lang = language(lang),
    )
}

/// What a question is answered from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// Every message of the range.
    Messages,
    /// The notes the question is about, and the messages around what they
    /// rest on.
    Sources,
    /// Every note, when no message could be looked up.
    Notes,
}

/// A conversation about the range: the system prompt, which the input
/// follows.
///
/// The rules come from a conversation in which the model, reading notes,
/// put one person on both sides of a dispute between two similarly named
/// groups, and when told so invented a story in which both were true.
pub fn chat(about: &About, basis: Basis) -> String {
    let input = match basis {
        Basis::Messages => format!("the messages themselves. {READING}"),
        Basis::Sources => format!(
            "notes taken from the messages, for orientation, then the messages the \
             question turns on and those around them. {READING} A line `…` marks where \
             messages of that day were left out. Where a note and a message disagree, the \
             message is right: answer from the messages, and cite them."
        ),
        Basis::Notes => format!(
            "notes taken from the messages — the days were too many to read \
             whole — one per line: `- YYYY-MM-DD [weight] what happened [#ids]`, where the \
             ids are the messages each note rests on. {STORIES} A note can be wrong about who \
             held which position; when an answer turns on that, say it rests on the notes."
        ),
    };
    format!(
        "You answer questions about what was said in {of} {span}. You get {input}\n\n\
         - Answer from the input only. If it does not say, say so plainly; never guess, \
         and never fill a gap from what usually happens.\n\
         - Keep apart things with similar names — two groups, two meetings, two documents, \
         two proposals. Say which one each statement is about, by who made it, its date or \
         its name. If you cannot tell whether two mentions are the same thing, say so.\n\
         - A person's position is only what their own messages say, about each thing \
         separately, each with its citation. Never infer it from whom they agreed or \
         argued with. Someone can be for one thing and against another: say both. If their \
         position changed, or their messages contradict each other, say so, with the \
         dates.\n\
         - When told an earlier answer was wrong, check the input again and say plainly \
         which version it supports — even if that is the earlier answer. Never invent an \
         explanation that makes both true, and do not apologise for what the input \
         says.\n\
         - Be brief and concrete: who, what, when, as written.\n\
         - After each claim, cite the one to three messages that show it most directly, \
         as [#id] or [#id, #id], ids taken from the input exactly.\n\
         - Answer in the language of the question; if it is Serbian, use Latin script, \
         ekavian.",
        of = about.of(),
        span = about.span(),
    )
}

/// Choosing the notes a question is about, so their messages can be read.
pub fn pick(about: &About) -> String {
    format!(
        "You get numbered notes taken from {of} {span}, then a conversation about those \
         days and its newest question. Choose the notes whose messages are needed to \
         answer that question: the notes it is about, the notes about any person, group, \
         meeting or document it names, and — when it follows on from earlier turns — the \
         notes those turns were about. Most relevant first, at most {PICKED}. Choose none \
         if no note bears on it. Output only the JSON object.",
        of = about.of(),
        span = about.span(),
    )
}

/// The most notes [`pick`] may choose.
pub const PICKED: usize = 12;

/// [`pick`]'s answer: note numbers, as listed.
pub fn pick_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["notes"],
        "properties": {
            "notes": {
                "type": "array",
                "items": { "type": "integer" },
                "maxItems": PICKED
            }
        }
    })
}

/// The paragraph above a by-topic summary.
pub fn overview(about: &About, lang: Lang) -> String {
    format!(
        "You get summaries of each forum topic of {of} {span}, each under its topic's name. \
         Write ONE paragraph of 2 to 4 sentences: the overall picture across the topics — \
         what the group was mostly busy with and what mattered most. No heading, no list, no \
         message ids. Only what the summaries say. {lang}\nOutput only the paragraph.",
        of = about.of(),
        span = about.span(),
        lang = language(lang),
    )
}

/// ReVision's `prompts/speech_merge.md` (0419dc7), word for word: two
/// transcripts of one recording into one (`speech::stitch`).
pub fn speech_merge(speech_lang: &str) -> String {
    format!(
        "# Stitch two transcripts of one recording\n\n\
         You get two transcripts of the same recording in {speech_lang}, written by two \
         different speech-to-text programs.\n\
         Each makes its own mistakes: one may mishear words into nonsense or into a \
         neighbouring language's forms, the other\n\
         may drop short words. Version A comes line by line, each line starting with its \
         number in brackets; Version B is\n\
         running text. Write each line of Version A again as it was most likely said.\n\n\
         - Where the two agree, keep that text.\n\
         - Where they differ, choose, phrase by phrase, the version that makes sense in its \
         sentence and in the whole talk.\n\
         - Use only words found in one of the two versions. Don't add, guess, rephrase, \
         correct grammar or tidy the speech.\n\
         - Where the two differ only in the form or spelling of the same word, write the \
         form standard in {speech_lang}.\n\
         - Keep each line's words on that line; a word of Version B that falls between two \
         lines goes on the nearer one.\n\
         - A line may start with a speaker mark (\"S1:\", \"S2:\"): keep it.\n\
         - Latin script.\n\n\
         Output only the JSON object: `lines`, one entry per line of Version A, in order: \
         `line` (its number) and `text`."
    )
}

/// The stitched lines: ReVision's `MERGE_SCHEMA`.
pub fn speech_merge_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["lines"],
        "properties": {
            "lines": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["line", "text"],
                    "properties": {
                        "line": { "type": "integer" },
                        "text": { "type": "string" }
                    }
                }
            }
        }
    })
}

/// The notes' shape. `maxItems` everywhere: without a cap Gemma has been
/// seen to loop on an id list ("487, 488, 489, …") until it hit the answer
/// limit.
///
/// `story` asks for the part's story first, as [`notes`] does; the merge,
/// which reads notes and not a stretch of messages, has none.
pub fn notes_schema(story: bool) -> Value {
    let mut schema = notes_only_schema();
    if story {
        // First in the object, so the gist is written before the details.
        let notes = schema["properties"]["notes"].take();
        schema["properties"] = json!({ "story": { "type": "string" }, "notes": notes });
        schema["required"] = json!(["story", "notes"]);
    }
    schema
}

fn notes_only_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["notes"],
        "properties": {
            "notes": {
                "type": "array",
                // 40 let a chaotic stretch come back as a note per joke
                // (2026-11-26, ЦМШ); 25 makes the model merge.
                "maxItems": 25,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["day", "weight", "what", "ids"],
                    "properties": {
                        "day": { "type": "string", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$" },
                        "weight": { "type": "string", "enum": ["major", "medium", "minor"] },
                        "what": { "type": "string" },
                        "ids": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "maxItems": 10
                        }
                    }
                }
            }
        }
    })
}
