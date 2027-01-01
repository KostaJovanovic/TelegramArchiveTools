# PLAN.md

Point `TelegramTools analyse` at a finished Telegram export and it writes one
self-contained `<chat> report.html` beside it. The Analysis view of
`TelegramTools.exe` is the same code with a window on it.

This file is the record of **why each figure is computed the way it is**, and of
the decisions that would otherwise be re-litigated every time somebody reads the
code. `CLAUDE.md` is the working guide; `REFACTOR.md` is the log of the rewrite
that produced the current shape.

## What it does, and what it refuses to do

The exporter's job ends when the files are on disk; this begins there. It reads
`result.json`, counts, and writes one file.

| | |
|---|---|
| input | one export folder, or one of the exporter's databases. Both layouts load without a flag: ours writes `result.json` per topic at the root, Telegram Desktop writes `chats/chat_<id>/result.json`. |
| output | one self-contained `report.html`, and optionally a `--stats` dump of every figure. |
| appearance | **dark only**; grey marks, red for the one mark a chart points at, a blue ramp for shading; each chart in a low panel with its method behind (?). Read on phones as much as desks. |
| network | none, ever. Not at read time, not in the report. |
| notes | a hand-written annotation file beside the export, optional. |

## Commands

```powershell
save.bat test               # fmt + clippy + every suite (what `save` runs)
save.bat save               # test + commit + push
save.bat build              # release, both exes into dist\
save.bat run                # the window
save.bat report <folder>    # write report.html beside an export
save.bat baseline           # both archives against the last recording
save.bat bless              # re-record the committed golden
save.bat clean              # report target\ size, then empty it
```

**`save.bat build` ships to `dist\`**: `TelegramTools.exe`, which holds the
window and the `analyse` command line, and `TelegramViewer.exe`, which has no
analyser in it. They live there rather than in `target\` because `cargo clean`
empties `target\` and `save.bat clean` is a menu entry two rows down.

**`--from-stats` opens no export.** `tga-report` depends on neither the reader
nor the metrics, so a recorded dump is the whole input. It is how the 42
existing notes were checked against the real KRGM archive without copying 173 MB
of other people's conversation to put an `events.json` beside it.

## Repo shape

```
tga-read      export folder -> model. No UI, no network.
tga-db        <chat>.sqlite -> the same model, through tga-read.
              Only tga-run depends on it — see below.
tga-docs      an attachment -> its text and the date it is really from.
              Only tga-run depends on it — see below.
tga-notes     the hand-written annotation layer, and the digest a model reads.
              MUST NOT depend on tga-read or tga-docs — see below.
tga-stats     the shape of every figure, and the dump's format. Data only.
tga-metrics   every figure, one pass over the export. No I/O.
tga-report    the ramp, the SVG marks, and the one HTML file.
              MUST NOT depend on tga-read or tga-metrics.
tga-run       running an analysis: the `analyse` command line and the window's
              workers. No toolkit. tt-app, the one executable, sits on it.
```

**The `tga-report` rule is the one that pays for itself.** The writer renders
from a `tga_stats::Stats` and nothing else, so a recorded dump replays through
it with no export on disk. The golden test and `--from-stats` both rest on that,
and so does the fact that the report can be changed and checked without a
333,582-message archive plugged in.

The shape lives in `tga-stats` rather than in either side, which is what lets
both depend on it without depending on each other. That crate is data and derives
and reaches nothing.

**`tga-notes` inherits the rule at one remove.** It carries the `Event` type
that `tga-report` renders, so a dependency on the reader there would reach
`tga-report` transitively. `write_digest` therefore takes a plain `digest::Row`
and the caller does the mapping from `Export` — four lines, in
`tga-run/src/cli.rs`, and the only price the rule charges anywhere.

**`tga-docs` is the same rule paying for itself a second time.** Reading a
`.docx` means a zip reader and an XML parser; reading a `.pdf` means a PDF
parser that panics on bad input. The obvious home for all three was
`tga-notes`, next to the digest they feed — and that would have linked a PDF
parser into every report, including one rendered by `--from-stats` with no
export on disk and no attachment to open. So they live in their own crate that
only `tga-run` reaches, `tga_notes::Attachment` is nothing but strings, and the
`Doc -> Attachment` mapping sits in the caller beside the `Row` one.

## The three rules that change numbers

Each of these was learned by getting it wrong, and each moves a figure rather
than a wording.

**Time is two clocks.** Anything with a calendar or a clock face on it reads
`Msg::when`, the export's naive local wall clock, because "who posts at 3am" is
a question about the clock in the room. Anything measuring a *duration* reads
`Msg::unix`, which stays monotonic across a DST change where the wall clock does
not. Decided once, in `tga-read`.

**A sender is a typed peer key, never a display name.** Grouping by name splits
one person across every name they ever had, and merges two people who picked the
same one.

**A forum topic is a thread**, so Telegram marks every top-level message in one
as a reply to the message that opened it. Read literally, 2,702 of the UA KOLAB
export's 3,518 "replies" become answers to a single message and the median
response time stretches to days. A reply whose `reply_to_peer_id` names another
chat is dropped too: its id belongs to that chat, and here it would land on an
unrelated message.

## Dark only, and red for one thing

There is one appearance. The window has one palette, the report emits one
`html.dark` block, and neither offers a switch — a light theme is a second
design to keep in step. The base tokens are the window's own, and
`the_dark_window_and_the_report_name_the_same_colours` holds them equal.

**Red means "look here", and only that** (2026-10-16 redesign, the account
holder's ask for something calmer). Bars are drawn in a muted grey (`mark`),
and the one mark each chart points at — the tallest column, the top of a
ranking — is the accent. When everything was red, nothing was.

**Shading is a blue ramp**, because almost every shaded figure is *magnitude*,
whose encoding is a single-hue sequential ramp, and a red ramp competed with
the red highlight. It is generated in OKLab (hue 232), and `palette::tests`
re-derives the ordinal checks — monotone lightness, an even step between
neighbours, the end step clear of the surface — from the hex values, so an edit
that breaks one fails the suite.

**A private chat gets two hues, coral and teal (`one`, `two`)**, and never
relies on them alone: the timeline puts one person above a line and the other
below it, the hour chart puts them side by side under a named key. Event kinds
stay shape-coded — ● ■ ▲ ◆ — for a measured reason: the four colours the
source timeline used scored ΔE 19.3 to normal vision and ΔE 6.9 to
colour-vision deficiency.

## The page

- **At a glance** opens it: four to six findings computed from the same
  figures as the charts (`sections/glance.rs`). Nothing is written by a model.
- **Every chart is a panel**: a title, one sentence saying what it shows
  (computed), and the method behind a (?) that opens on a tap. The method used
  to be a paragraph under every chart, competing with the data.
- **A sticky bar** holds the sections that rendered (built from what was
  written, so no link scrolls nowhere), the search, and the Focus pill.
- **People is one table** — who posted, who is on the member list and never
  did, who posted without being on it — filtered by chips rather than split
  into sections, with each person's @handle under their name.
- **Focus**: tap a name and the page draws that person over the timeline and
  the hour chart and marks their rows, bars and dots. Only the 30 loudest have
  bars to draw (`focus-data`, JSON); anybody can be marked.
- **Phones**: the marks whose labels are the point (ranked bars, columns, the
  time axis) are HTML, so their text is the page's size on any screen
  (`charts/html.rs`); heat grids, the matrix and the network pan in a frame at
  a readable size; the people table folds to one line a person that opens on a
  tap.
- **A private chat** (exactly two people posted) gets its own layout: a
  mirrored timeline, both people's hours side by side, a side-by-side panel,
  and none of the group's rankings, matrix, network or comings and goings.
- **Sections fold**, remembered per report in localStorage; columns sort.
- **A long list shows seven** (2026-10-25, the account holder's ask): every
  ranked bar list and table in a panel, the people table and the topics
  included, puts its rows past `charts::CLIP` behind Show more. The rows are
  all in the document, marked `cut`, and only a page running the script hides
  them, so with scripting off the list is whole and there is no button. A
  search shows them all; a sort cuts a list that was not opened again in its
  new order. The bar a chart points at is never cut — its sentence names it —
  and the tables inside an "…as numbers" view (`table_all`) are whole, since
  that view is already folded away and is the complete figures.
- **On a phone a wide table is a stack of cards** (2026-10-25, the account
  holder's ask). A table of four columns or more, or one with text past its
  first column, is `stack`: every cell carries its column as `data-l`, and
  under 820 px the row becomes a card — the first cell its title, the rest a
  wrapping run of "label value" pairs — while the header stays as one row of
  sort buttons that pans. Two-column tables of numbers keep their table.
  Alongside it: anything a thumb presses is at least 30 px, the micro-type
  is 11 px, and a chart that pans is drawn a quarter wider so its labels
  reach the page's own size. A take names a month as `Jan 2026`, because
  `2026-01` broke at its hyphen. Checked by loading the page in a 390 px
  frame: `scrollWidth` equals the width, nothing outside a pan region
  overflows.

## What the design does not carry

Things the source timeline did that this does not, each of them a decision
rather than an omission:

1. **Nested boxes.** The source sat tiles inside cards inside panels. Here a
   chart gets one low panel and nothing nests.
2. **Hues for categories.** Four note-kind colours, replaced by shapes. See
   above.
3. **Repeated chrome.** The date range in the nav bar and again under the page
   title; "all topics" beside the kind filters that already do that job.
4. **Scale mismatches.** Day-of-week is seven numbers; it does not get seven
   bars 150px tall.
5. **Cell borders and gaps** in the hour-of-day heatmap, which turn a field into
   a grid of buttons.

## The one-file budget

Self-contained means one file: fonts base64'd into the stylesheet, every chart
inline SVG, no folder beside it and no request to anything. An archive is
something you keep, and a report that needs a CDN is a report that stops working
the year the CDN does.

More data does not threaten that, because the data is aggregated before it is
embedded — never raw messages.

**Measured, and the budget is met:**

```
              report    stats dump   read+render
UA KOLAB      520 KB       229 KB       0.19 s
KRGM          868 KB       853 KB       5.5 s     (333,582 messages, 10 topics)
KRGM + notes  922 KB                              (with the 42 hand-written events)
```

**All of the saving came from one place, and it was worth measuring before
guessing.** Drawn the obvious way, KRGM broke down as 275 KB of type, 275 KB of
everything on the page, and **969 KB of presence rows** — 260 of them, one per
person and per topic, at 64% of the document. Nothing else was worth touching.
Three changes to that one chart took it to 301 KB:

- the per-cell `fill` became five CSS rules;
- the per-cell `<rect>` became one `<path>` per shade, so a row is at most five
  elements however long the archive is;
- the per-cell `data-tip` became one `data-n` on the row, with the bucket labels
  written into the document once.

None of them drops a number, the chart is still drawn entirely server-side, and
the last one improves what it shrinks: hover now answers anywhere along a row,
including over the silent days, where before there was no element to hover.

**Interactivity is the real tension.** Pan, filters and search are what make the
page worth opening. The rule that keeps it an archive: **every view is rendered
server-side into the SVG, and JS only filters and pans what is already drawn.** A
report that renders blank with scripting off has stopped being an archive.

**Speed.** The read is the whole cost — on KRGM it is most of the 5.5 s, and the
counting and rendering are under a second between them. Anything above a couple
of seconds there means the model is being built wrong, not that the archive is
big.

## The notes file

Counting tells you how much was said. It cannot tell you what any of it meant,
so that part is not computed: it is written by hand, in a file beside the
export, and the report pins each entry onto the timeline as a marker.

```json
{ "coverage": { "from": "2025-09-05", "to": "2025-10-05",
                "level": "prekretnice", "note": "..." },
  "events": [ { "d": "2025-09-27", "t": "01:00", "title": "...", "text": "...",
                "kind": "pokret|organizacija|drama|produkcija",
                "w": "major|medium|minor",
                "who": ["name exactly as it appears in the export"],
                "tags": ["..."] } ] }
```

Two layouts load, field by field, with no mode flag: `date`/`d`/`start` are all
a date, `summary`/`text` are both the body. A file mixing them is somebody
editing by hand rather than an error.

Three properties, each of which was earned:

- **Nothing in it is trusted.** It is written outside the program, so every
  string is escaped on the way into the HTML like any other hostile value, and a
  malformed entry is dropped rather than raising. An unreadable annotation must
  not cost you the report — which is why `tga_notes::load` returns no `Result`.
- **A `who` that names nobody says so.** Run against the archive those 42 notes
  were written about, six of the credited names match no one in the export. That
  is not a bug in either file; it is the export spelling them differently, which
  is a thing the reader can go and fix, and it is invisible unless the report
  points at it.
- **`coverage` is the field that changes what the page means.** "31 of 275 days"
  turns ten months of empty timeline from *quiet* into *unread*, which is the
  opposite claim, and no amount of counting could have told them apart.

## Beyond counting

`tga-metrics/src/dynamics/` holds five figures the counting elsewhere leaves
unanswerable:

| | | on KRGM |
|---|---|---|
| `pairs` | reply edges collapsed onto unordered pairs, ranked on `min(there, back)` rather than the total | 4,007 mutual, 2,355 one-way |
| `answer` | median reply latency by the hour the *parent* was posted | fastest 03:00 at 22 s, slowest 08:00 at 39 min |
| `tenure` | first, last, active days, days dormant, and a status per person | 137 active, 32 fading, 81 long gone |
| `retention` | active / new / stayed / came back / lost per month, silent months included | 10 months, 82.2% kept |
| `depth` | reply-chain length, 2 up to 8+ | deepest 22, mean 2.5 |

- **`pairs` is the figure the graph section cannot give.** A directed edge
  cannot tell a conversation from a broadcast: on UA KOLAB the heaviest pair
  exchanges 249 replies at a balance of 0.08 — one person answering another who
  almost never answers back — while a 9-and-9 pair at balance 1.00 is a genuine
  correspondence. Ranked on the total the second is invisible; ranked on the
  smaller direction it comes fourth.
- **`tenure` is measured against the archive's last day, not today.** An export
  is a fixed document, and reading the same file a year later must not silently
  reclassify everyone in it as gone.
- **`retention` keeps silent months on the axis.** Closing a six-month gap into
  a single step reports the first month after it as ordinary retention.
- **"Stayed" and "came back" are different people, and split a month's active
  with "new".** Stayed spoke last month too; came back spoke at some point
  before but not last month. The first is still serialised under its old key,
  `returning`, so recorded dumps keep reading; `came_back` is the new key, and a
  dump without it renders the column empty. Until 2026-10-15 only the first
  existed, under the name of the second, and somebody back after six months was
  counted nowhere.
- **It costs 0.16 s and 27 KB** on a 333,582-message archive: one extra pass
  over the replies.

**The matrix and the network count every link, and the dump keeps a few.** Both
used to be drawn from the 400 strongest links the dump stored, so in a large
group a weaker pair read as "never", the people left out were undercounted and
the most connected person was the one with the strongest links. Who is shown, and
what joins them, now comes from the full counts; `conversation.edges` stores only
the links among the sixteen in the matrix (`conversation.matrix`), and a dump
without that field is drawn the old way.

## Six more (2026-10-25)

The account holder asked for more of the archive to be analysed, and chose
six: three things the reader used to drop, three new readings of what it
already had. Each is an `Option` branch of `Stats` (`polls`, `voice`,
`history`, `trends`, `reactions`, `words`), `None` in a dump recorded before
it, which renders no section, for the reason `dynamics` is one.

| branch | section | what it answers |
|---|---|---|
| `polls` | Polls | every poll: question, each answer's tally, who asked, per month |
| `voice` | a panel in What was said | voice notes and round videos: who, how long, per month |
| `history` | Group history | renames, pins (with what was pinned), topics, photos, calls |
| `trends` | Over time | top-3 share, reply share, median reply, words, attachments, reactions, month by month; who led each month |
| `reactions` | Reactions | which reactions, the share of messages reacted to per month, each person's received and given |
| `words` | Words | each person's, topic's and month's distinctive words; Cyrillic against Latin |

The reader carries four new `Msg` fields for them: `poll`, `duration`
(`duration_seconds`), and, on service messages only, `title` and `pinned` — an
audio file has a `title` of its own.

The rules that change what they say:

- **A poll is tallies, never voters.** Desktop records how many chose each
  answer and nothing about who; the method says so rather than leaving it to
  be guessed. A forwarded poll is listed and is not counted as its
  forwarder asking. The newest 300 are listed.
- **The history leaves joins and removals to Coming and going**, which charts
  them; a group that grew by link has hundreds and they would bury the dozen
  entries the log is for. They are still counted in `kinds`. The newest 400
  are listed.
- **Every month-by-month ratio is the archive figure computed on one month**,
  same definition, same cap: words per message is over messages with text, a
  reply's latency is epoch seconds under `LATENCY_CAP`, and a month with
  fewer than 20 timed replies has no median (`None`, drawn as an empty slot
  whose tooltip says *no reading*), for the reason an hour does in `answer`.
  A private chat gets no top-three share and no table of who led.
- **What a person gave in reactions is a floor.** Only reactors Telegram
  named are countable; the method states how many of the total that is.
  Custom emoji are pooled as one entry, their ids (ours) and sticker paths
  (Desktop's) meaning nothing to a reader.
- **Distinctive, not frequent.** Words are scored with the log-odds ratio
  with an informative Dirichlet prior (Monroe, Colaresi and Quinn 2008),
  the archive itself as the prior at a weight of 10,000 pseudo-uses, as a
  z-score; a word needs 4 uses in the group and 3 letters. That needs no
  stopword list, which matters in a chat that switches language. A word
  counts once per message, so one pasted page cannot make its vocabulary its
  poster's; forwarded messages are nobody's words; links, @handles and #tags
  are not words. People need 300 word-uses for a list (30 at most), and
  topics and months get lists only when there are two or more to compare.
- **Serbian Cyrillic is counted as Latin** (`latin_of`, the Serbian alphabet
  only — a Russian letter is left as it is), so *да* and *da* are one word.
  A word is shown in Cyrillic where most of the group's messages using it
  wrote it so, spelled the way it was first met.
- **Script is counted in letters, not messages**, links left out, so a URL
  does not make a Cyrillic writer Latin. Under 1% of the minority script the
  section says so in a sentence instead of drawing two empty charts.

**Measured** on the 528,346-message, 33-topic database on `L:` (profiled
inside `analyse`): polls 0.01 s, voice 0.07 s, history 0.01 s, trends 0.09 s,
reactions 0.14 s, words 0.75–0.86 s — about a second between them, most of it
tokenising. Words began at 2.06 s; one pass instead of two (the spelling is
decided from a per-group Cyrillic tally rather than a second walk), one reused
buffer per word instead of two strings, months found by arithmetic
(`util::MonthIndex`) and keys borrowed (`People::key_ref`) took it there. A
faster hasher saved another 0.1 s and was not kept. Every existing figure was
byte-identical before and after on that archive, on the UA KOLAB database and
on `reference\`. The report grew from 1,305 KB to 1,565 KB there: trends 15 KB,
words 61, reactions 18, polls 88, history 68, voice 7. The two lists are most
of it; their caps are the lever.

The golden carries all six: `tools/make_fixture.py --graft` replaces just
these branches with a scrubbed dump of `reference\` (questions, answers,
pinned text, history titles and every word replaced; names and keys from a
scrub of their own), leaving every number the golden already pinned
untouched.

## The database export

TelegramExporter grew a third output format beside HTML and JSON: one
`telegram.sqlite` per export root that accumulates across runs instead of a
fresh folder per pass. A run with **only** that format on writes no
`result.json` at all, so the first such export was invisible here — `load`
failed with "No result.json under …" and there was nothing else to try.

**It is a different container, not a different format**, and that is the whole
design. `messages.payload` is the message map `result.json` carries, key for
key; `topics.head` is the header minus the three keys the tables hold instead
(`name` is `topics.title`, `type` and `id` are the `chats` row). So `tga-db`
reads rows, puts those three keys back, and hands the maps to
`tga_read::one` and `tga_read::header_topic`. Nothing about a message, a clock
or a thread is decided twice — which is why `member` and `header_topic` became
public rather than being copied: the `@` strip and the `topic_id`-is-`root`
rule are exactly what two readers drift apart on.

The test that earns the design is `a_database_and_a_folder_of_the_same_json_read_the_same`:
one fixture written out both ways, both readers run, every message compared
field by field. If the claim above ever stops being true, that is where it says
so.

Three things the format knows that a folder never could:

| | |
|---|---|
| `deleted_seen` | a message Telegram no longer returns, kept, dated when it went missing |
| `versions` | the payload before each edit |
| `runs` | when each pass ran, in which mode, and what it found |

**A deleted message stays in the figures.** Filtering it out would make the
archive agree with Telegram, which is the one thing the format exists not to
do; a message that was said is part of the history whether or not it can still
be fetched. The count is printed instead, so nobody tries to reconcile the
report against the live chat and quietly loses. `versions` and `runs` are read
but not modelled — the report has no section for an edit history, and inventing
one was not this change.

**A member is somebody on the current list.** The `participants` table keeps
everybody it has ever seen, and every one of them used to count as a member, so
the group looked bigger than it is and nobody had ever left. `participants_of`
now says who is on the newest whole list: a read that broke off or stopped at the
member limit cannot say who left, so it only adds to the whole one before it. The
rest are `Export::past_members`: people with a name and a handle, in no member
count.

Two smaller decisions:

- **Read-only, always.** Opening SQLite for writing takes a lock and can write
  into the database. The exporter may be writing that very file; an analyser has
  no business doing either to somebody's archive. **The test used to say that
  no `-wal` or `-shm` appears, and that was only ever true of its hand-built
  fixture,** which was in SQLite's rollback mode. The exporter writes WAL, and
  SQLite cannot let even a read-only connection into a WAL database without
  creating the shared-memory index and an empty log beside it. Every database
  in the corpus folder already carried the pair. Since the merge the fixture is
  written by the exporter's own `Store`, and the test now holds what was meant:
  the database's bytes are unchanged, and nothing is written into its log.
- **Read through the exporter's reader.** `tga-db` used rusqlite until the
  merge into TelegramTools. In one workspace that is a second SQLite beside the
  libsql grammers already links, and one binary carrying both fails to link. It
  now reads through `tgx_archive::Store::open_read`, and `tools/merge_check.ps1`
  showed the port changed no byte of any report, stats dump or model field on
  three databases (221,680 messages).
- **`chat_titles` exists separately from `chats`** because the window
  revalidates on every keystroke in the path field, and counting messages per
  chat is an index scan over the whole table. The field only needs to say what
  the file is.

## What a document is, and when it is from

The digest used to render an attachment as `{"media": "document"}` — a marker,
on the reasoning that a filename tells a model nothing and costs it tokens.
That is true of `photo_2649@07-01-2026_20-19-54.jpg`, which the exporter
invented, and false of everything a person named. In the KRGM re-export, 695
messages carry a document and **610 of them have an empty `text`**: the message
*is* the file. Those rows said nothing at all.

`tga-docs` reads them. `.txt` (with a BOM and encoding guess), `.docx` (a zip
holding `word/document.xml`), `.pdf` (the text layer, when there is one — a
photographed page has none and there is no OCR here). Whole text, capped at
20,000 characters, and a PDF is checked before it is parsed: one whose forms
draw themselves, or that unpacks to far more than its size, is refused, because
the parser would take the whole program down with it; the median zapisnik is 5,014, so the cap catches 42
documents out of 365 and the 1.6 MB outlier that would otherwise outweigh a
month of conversation. Cost on the 450,817-message export: **2.49 MB added to a
65.4 MB digest, and about four seconds.**

**The date is the hard half, and it is why this is a crate and not a function.**

| where | what it says |
|---|---|
| the filesystem | nothing. Every file carries the export's own mtime — all 44,000 say `2026-08-27` |
| the message | when it was *posted*, which is right until somebody uploads an archive |
| the filename | the real date, in eight formats, half of them without a year |
| the text | the real date, when the document bothers to state one |

The drift is not hypothetical. Five zapisnici dated 2024-12-30, 2025-01-05,
2025-01-12, 2025-01-29 and 2025-02-04 were all posted on the afternoon of
2025-09-24 — 232 to 268 days late. Dated by the message, a whole winter of
meetings becomes one spike in September.

So `dates::infer` runs a ladder and *names the rung it stopped on*, because a
reader who cannot tell a written date from a guessed one cannot discount it:
`filename` (134 of 667), `content` (83), `filename+posted` (53), `posted`
(397 — and most of those are position papers that genuinely carry no date).

Four things it took real filenames to learn:

- **Day comes first.** `06.07.2026` is the sixth of July. Every document in
  both corpora is Serbian; reading it American moves a third of the zapisnici
  to a different month.
- **`Izveštaj_RJMM_2004_0305.pdf` is not from 2004.** It is a weekly media
  report covering 20 April to 3 May. Read as a year it dates the document 8,108
  days before it was posted — so the `DDMM_DDMM` range is tried *after* every
  full-date pattern has failed, which is what keeps a real `2004-03-05` safe.
- **`15.6.txt` has no year and no date inside it.** The year comes from the
  post date and the rung says `filename+posted`, so the guess is visible. The
  first version rolled the year back whenever the date fell *after* the post,
  which dated `ФМК X ФПН - Шетња 01.10.pdf` — a notice posted on 28 September
  for a walk three days later — to October 2024. Announcements run ahead;
  only a date more than half a year ahead is last year's.
- **`1. 11. 2025` is a date and `1.\n2.\n2025` is a numbered list.** Serbian
  prose spaces the dots, so the separator allows spaces — but `[ \t]` and never
  `\s`, because minutes are enumerations and a newline would turn every one of
  them into a February.

The first date *written* wins, not the earliest: a zapisnik opens with its own
date and then refers back, so sorting chronologically would date it by the
oldest thing it mentions. The chronological span is still reported separately,
as `from`/`to`/`n`, because "when is this from" and "what period does it
discuss" are different questions and a media report answers them differently.

URLs are blanked before the text is scanned. One corpus file is 180 lines of
`https://promevent.rs/matursko-vece-ff-ucenici-2026/`, and every one of those
slugs ends in something that reads as a year.

## Verification

**`save.bat baseline` is the load-bearing check.** It runs the program over both
real archives and compares the whole report and the whole stats dump, byte for
byte, against a recording. Three legs: `ua-kolab`, `krgm`, and `krgm-notes`,
which passes the 42 hand-written notes so the annotation layer's markup — the
rail, the markers, the cards, the coverage band, the "matches nobody" list — is
covered too.

| corpus | messages | topics | baseline | what it covers |
|---|---:|---:|---|---|
| `N:\telegram export\UA KOLAB TELEGRAM` | 6,643 | 4 | yes | the folder reader |
| `J:\temp pureraw\KRGM*` | 333,582 | 10 | yes | the folder reader, at size |
| `N:\telegram_export\KROVNA RADNA GRUPA ZA MEDIJE*` | 450,817 | 33 | no | 150 docx, 238 pdf, 9 txt |
| `L:\9 telegram export\telegram.sqlite` | 7,077 | 7 | no | the database format |

The fourth is not a folder. It is UA KOLAB re-exported with only the Database
format on, so it contains no `result.json` at all — an export the folder reader
cannot see, which is the only kind that proves `tga-db` is doing anything. Its
media was fetched under a size limit: 2,217 messages carry a `file` key and
1,920 of those read `(File exceeds maximum size…)`, which is already
`SKIPPED_PREFIX` and so lands as `media_saved = false` with no special case.

The third is the same group re-exported later and is the only one with its
media downloaded, so it is what `tga-docs`' corpus test reads. Neither it nor
the fourth is a baseline leg: adding one would mean recording another pair of
files, and neither proves anything about the *report* that the first two do
not.

Two traps in that export, both of which cost an afternoon:

- **`missing_media.txt` is not an attachment.** There are 30 of them, one at
  each topic's root, and only 5 real text files — the rest of the `.txt` count
  is the exporter's own log of downloads it failed. Anything walking the tree
  for documents looks in `<topic>/files/` and nowhere else.
- **133 of the 283 referenced `.docx` are not on disk.** `media_saved` says the
  export meant to save them. A document that reads as empty is a missing file
  far more often than a broken parser, so check the disk before the code: the
  150 that are there all come apart, every time.

Re-record with `save.bat baseline record` **only** for a change that is meant to
alter the output, and read the diff first.

**Neither corpus goes into git**, and neither does the baseline: both are
verbatim chat history from real people. The committed
`tga-report/tests/fixture.stats.json` is a real stats dump scrubbed by
`tools/make_fixture.py`, and `tests/synthetic/` is hand-written. Neither names
anybody, which is why they can be committed and run on a fresh clone with no
drives. They catch drift; they do not claim correctness.

`.gitattributes` forces `-text` on every golden and on the two asset files,
because a CRLF checkout would fail every byte-for-byte compare; `eol=crlf` on
`*.bat`, because cmd's `goto` cannot find a label in an LF-only batch file; and
`binary` on `*.ttf`, because a converted TTF is a font that no longer parses.

## Where this came from

It began as a port of a Python analyser, and for a while that original was the
oracle: the same two archives run through both, and the numbers *and the HTML*
diffed character for character. That was worth having — it checked 4,000 lines
of statistics against a working implementation rather than against reasoning —
and it is gone, along with the frozen second render path that kept it alive past
its natural expiry. `REFACTOR.md` records what that cost and what replaced it.

What survives from it is in the code as comments, and is worth keeping: the
rounding rule, the tie-breaks, the recorded force-layout coordinates, the two
notes layouts. Those are facts about behaviour, not about provenance.

## Still open

- ~~A database export loses its attachments.~~ Done in TelegramTools phase
  3: `tga_docs::read_bytes` beside `read`, and the digest joins a message to
  its stored file through `tga_db::media_index` (`tga_run::cli::Stored`). A
  file on disk is still read from disk first, so a folder export's digest is
  unchanged.
- **`versions` and `runs` are read and then dropped.** The database keeps the
  payload before each edit and a record of every pass. Neither has anywhere to
  go in `Stats` and the report has no section for either, so `tga-db` exposes
  `edits()` for the count and the CLI prints it. An edit history on the
  timeline is a real feature and was not this change.
- **The notes still only cover one month of one topic of one archive.** The
  machinery is finished and proven; what is missing is writing more of them.
  `TelegramTools analyse <folder> --digest` produces what a model reads, `analysis/EVENTS.md`
  tells it the shape, and `--from-stats ... --notes ...` re-renders in a second
  without touching the export.
- **The language handshake — decided against, 2026-10-13: reports are
  English.** Checked in TelegramTools phase 3: the exporter does **not** ask
  which language an export is in, and the report has no string lookup
  (`lang="en"` and every label are literals in `tga-report`). Both halves
  would be new, and a language setting with no second language is a control
  that does nothing. The account holder chose English only. Reopen it only
  with named languages and someone to write the strings. The original note
  follows, for the record. The exporter asks the user which language the
  export is in; the analyser should follow what the export says, which means the
  answer has to be recorded inside the export folder. It cannot go in
  `result.json` — that file is byte-exact with Telegram Desktop's own output —
  so it goes in a sidecar at the export root. A Desktop export has no such
  sidecar and never will, so a missing file is the normal case: fall back to
  English and say nothing. The report is already built with its strings behind
  one lookup, so wiring it in stays mechanical. Since the merge into
  TelegramTools both halves are in one repository; `TELEGRAMTOOLS.md` phase 3
  carries it.
- **`reference/` must not be deleted.** It is the text half of the reference
  Desktop export, which the exporter's replay legs are compared against, and
  `tga-read`'s real-data test falls back to it. See "The oracle" in `CLAUDE.md`.
