# Summaries: what happened in a chat, by the local Gemma

The plan for a new rail view that asks a local model to summarise a date range
of one chat. The phases at the end say what comes first.

**Status (2026-10-14): all four phases built.** `crates/tga-sum` (pipeline,
loopback client, server keeper), `tga_run::summary` (reading, the CLI, the
window's workers), `tt-app/src/shell/summaries.rs` (the view) and Settings ›
Summaries. Tested against a stand-in server
(`crates/tga-sum/tests/fake_server.rs`) and photographed with the synthetic
export; **not yet run against Gemma**, and the prompts are untuned until the
account holder has judged real output.

What changed from the plan below while building it:

- **A summary is saved as soon as it is written**, as the CLI does, rather than
  on a Save button; the **Saved** list and "a range already summarised opens at
  once" rest on that. Running again with the same options overwrites the file.
- **The command line attaches only.** Starting a server needs the paths in
  Settings, which `tga-run` cannot reach; the window starts one.
- **The quick ranges** are Last day / Last 7 days / Last 30 days, counted back
  from the chat's last message, not from today: a chat may have ended.
- **The estimate is counted from text length** (three characters a token),
  without the documents; the cuts themselves are counted by the server's
  tokenizer.
- **ReVision's server and models, with no button.** The first build had a
  "Find ReVision's" button that copied the paths into Settings; the account
  holder did not want to find anything. A `Model\` folder beside the exe was
  tried next and dropped: they asked for the same server and the same model
  folder as ReVision. Blank paths now mean ReVision's data folder, found on
  its own (`server::revision_data`), shown in Settings with **Open**.
- **Merging says where it is, and is kept (2026-10-15).** A long range came
  to 1,332 notes, 132,403 tokens, and the status read "merging to fit 14000"
  for over ten minutes. A round is a call per group of notes, about thirty
  here, so the status now names the round, the group and the minutes left,
  timed from the calls so far. Each group's merged notes are cached like a
  part's, keyed by the merge prompt and the group's text, so a question about
  the same days, or a re-run, does not merge them again.
- **Independent of ReVision (2026-10-15, the account holder's ask).** They
  reversed the decision above: the app should not depend on ReVision. Now one
  **models folder** (`summary_models`, default `Models\` beside the exe),
  chosen with Browse. It holds `llama-server.exe` and the `.gguf` files, each
  directly or one folder down, so an unzipped llama.cpp release or a model's
  own folder needs no setting. **Model** is a dropdown of the folder's models
  (projectors, embedding models, the OCR and later pieces of a split model
  left out). The first Gemma is used until one is chosen, or when the chosen
  file has gone. A server already on the port is accepted if it runs the
  chosen file even when it is not a Gemma. The OCR comes from the same folder,
  and in a folder of its own any `mmproj` counts as its projector, since
  downloads often name it `mmproj-F16.gguf`. *How to add a model* sits under
  the section, a short version of `docs/MODELS.md`: llama.cpp from GitHub,
  then a GGUF from Hugging Face chosen by card memory. `revision_data` and the
  "ReVision's llama-server" naming are gone. ReVision's numbers stay: they
  were measured there.
- **Photos are read (2026-10-15, the account holder's choice).** Before Gemma,
  the range's photos go through ReVision's OCR: PaddleOCR-VL 1.5 from
  `models\paddleocr-vl\`, its profile (`-c 32768 -ngl 99 --jinja -np 4`, the
  projector on the card, the model's chat template), four at a time, `OCR:` at
  temperature 0, then ReVision's loop cut and Cyrillic fix, and fewer than 25
  letters counts as no text (`tga_sum::ocr`, after `studio/images.py`). The
  text goes into the line as `[photo with text: …]`, capped at 1,500
  characters; `prompt::VERSION` went to 2 for the sentence explaining it.
  - **One model on the card.** `Keeper::ensure` takes a `Want` and stops the
    server it started when the other model is wanted, so a run is OCR, then
    Gemma (a reload of Gemma only when there were photos never read). A
    foreign server is never stopped: ReVision's Gemma on the port means the
    photos are skipped, and the status line says how many.
  - **Read once.** `cache\photos.json` keeps each reading, empty ones too,
    keyed by the OCR's file name and the picture: `kind:file_id` in a
    database, path and size in a folder export. Saved every 40 photos, so a
    stopped run keeps what it read. The command line uses these readings and
    starts no OCR.
  - **Not like ReVision:** no image decoder is linked, so WebP is skipped and
    no photo is shrunk to 1,920 px; and a capital in a word that is not all
    capitals stays capital in the Cyrillic fix (`Йован` → `Јован`).
  - **Off switch:** Settings › Summaries › Read photos and recordings
    (`summary_photos`, on by default).
- **Linked pages are read (2026-10-20, the account holder's ask: "use the
  same system" as ReVision).** `tga-links` ports ReVision's
  `studio/links.py` and `studio/linkfetch.py`. Chosen with the account
  holder: for summaries; fetched at summary time, for the days asked, kept
  per chat; Telegram links skipped.
  - **Find:** every link in a message's text, a `text_link`'s target and the
    link preview's address (`tga_read::Msg::links`), cleaned as `links.clean`
    does — so one page shared five times is one fetch.
  - **Fetch, by kind** (`links.kind_of`): a page's main text and metadata; a
    public Google Doc, Sheet or Slides exported as text; a public Drive file
    downloaded and read by `tga-docs`; a social or video page's public preview
    (X through its oEmbed). Meeting rooms, payment pages and Telegram links
    are never fetched. ReVision's statuses (`read`, `failed`, `login`,
    `noaccess`, `gone`, `folder`, `skip`); only `failed` is tried again.
  - **ReVision's politeness:** 4 sites at once, each host one request at a
    time, 2 s apart, 25 s timeout, 10 MB a page and 100 MB a file, its browser
    and preview user agents.
  - **Not like ReVision:** trafilatura is `dom_smoothie` (Readability); no
    yt-dlp, so a video is its preview, not its subtitles; no images are kept;
    no model reads each link into a card of its own — the page sits beside
    the message, and the summary's own calls read it. The "Preview, then
    page" choice comes to the page's own Open Graph preview when it has no
    article, because no export here carries Telegram's preview text.
  - **Added, not in ReVision:** nothing on this machine's network is fetched.
    Every hop, redirects included, is resolved first and refused if an
    address is loopback, private, link-local or CGNAT (an IPv6 address that
    wraps one included): a message can link `http://127.0.0.1:8080`, which is
    the model server. The connection goes to the addresses that were checked,
    never to a second lookup, and the kinds never fetched are checked at
    every hop too, since a short link can lead to an invite.
  - **In the line:** `[linked page "title" (site, published day): text]`, the
    text cut at 20,000 characters (ReVision's `TEXT_CAP`), which the pages of
    one message share. `prompt::VERSION` 6 for the sentence explaining it.
  - **Switch:** Settings › Summaries › Read linked pages (`summary_links`,
    **off** by default); `summarise --links` on the command line. A question
    uses the pages a summary fetched and fetches none.
- **ReVision's sizes and rules (2026-10-15).** A summary skipped a discussion
  the account holder knew mattered. Parts were 8,000 tokens and one call took
  up to 16,000 — while ReVision's 47%→79% finding, quoted in the code, was
  measured at 4,500. Now: parts of 4,500; one call only up to one part; at most
  14,000 tokens of notes or days in any other call; messages cut at 1,500
  characters; trivial messages dropped unless answered, all as ReVision. The
  notes prompt took ReVision's `events.md` rules in general wording — a
  discussion is one note from start to outcome, with who held what; one that
  ran long is `major` even with no decision; every meeting is its own note —
  and the final prompt says discussions count. `prompt::VERSION` 3. Not taken:
  ReVision's 3-hour session cut (days and the longest gap still decide), its
  facts and glossary block, and its `PIN`/`obrisano`/`⏎` markings.
- **A document is read whole (2026-10-16, the account holder's ask).** Its text
  was cut at 1,500 characters like a message's; now only `tga-docs`' own
  `MAX_CHARS` (20,000, an outlier cap) bounds it. A message is never split, so
  a long document is a part of its own, larger than `PART_TOKENS` and still
  inside the 32K context; a question that cannot fit the messages behind its
  notes answers from the notes, as before. No `prompt::VERSION` bump: notes are
  cached by the part's text, which changed.
- **Loaded while the view is open (2026-10-15).** The idle clock unloaded
  Gemma two minutes after a summary, so the first question after reading one
  waited for the model to load again. Now the clock runs only after the
  Summaries view is left (the Viewer, reached from a citation, counts as
  still here); `Unload after` is minutes after leaving.
- **Ask about the days (2026-10-15).** A question box under the summary.
  `tga_sum::ground` reads the form's days — whole up to 14,000 tokens, else
  the same notes a summary takes, from the cache — and `answer` streams a
  reply with checked citations, with up to ~4,000 tokens of the conversation
  so far. The grounding is kept per chat, days and scope; other days start a
  new conversation. One model call at a time: a question waits for a summary
  and the other way round.
- **Answers that keep things apart (2026-10-15).** Over a long range, Gemma
  answered from notes, put one person on both sides of a dispute between two
  similarly named groups, cited ten ids a claim, and when told it was wrong,
  invented a reconciliation. Four changes:
  - **The messages behind the notes.** Over notes, a question first gets a
    pick call (JSON, at most 12 note numbers, given the last 3 turns so a
    follow-up resolves); the answer then reads the picked notes "for
    orientation" and their messages ±3, ±1 or ±0 — then fewer notes — with each
    shown message's reply parent, fitted beside the conversation by
    `/tokenize`. Only those ids may be cited. Nothing picked → all the notes,
    as before.
  - **The chat prompt's rules:** answer from the input only; keep similarly
    named groups, meetings, documents and proposals apart and say which is
    meant; a person's position only from their own messages, per thing, never
    inferred from whom they sided with, both stances said when they differ,
    changes dated; when told an answer was wrong, re-check and say which version
    the input supports — no invented reconciliation, no apology for what the
    input says; cite the one to three most direct messages. Not taken: the
    model's own suggestion of a forced `[Name]: [stance] on [object]` answer
    format.
  - **The notes prompt** names each position's holders one by one ("X wanted A;
    Y and Z were against") and never "X and others" across positions, keeps
    similar things apart by maker, date or name, and cites each named person's
    own message; merging never moves a person or folds positions. The final
    prompt says the same in one sentence. `prompt::VERSION` 4: every cached
    note is taken again.
  - **Citations capped.** `[#a][#b][#c]…` with only spaces between is one
    citation, written `[#a, #b, #c]`: unknown ids out, repeats out, then the
    first three.
- **What a CMŠ Brief got wrong (2026-10-20).** The 26B-A4B against Opus 5.5
  on the same 24 hours (1,048 messages, 18 parts). Each fix answers one
  mistake, found by reading the notes the final call was given:
  - **A demand written as a decision.** One part's note said the kolo was
    agreed to go unannounced; it rested on one person's appeals. The notes
    prompt now says a decision is only a vote, a poll adopted or the people
    responsible agreeing, and a proposal or appeal is told as one; merge and
    final say it too.
  - **One document, eight notes.** The program for the website took eight
    notes, one per section, and with them a bullet over the day's disputes.
    A document is now one note: who shared it, what it is, what it decides or
    asks for. Its contents are `prompt::document`'s.
  - **A neighbour's id.** Over notes, the final call was checked against
    every id in the range, so #21280 passed for #21281's journalist. It is now
    checked against the ids the notes it read carry.
  - **Nine bullets for "2 to 6".** A Brief's bullets past the sixth are
    dropped as they stream (`Bullets`), and a limit that fell among them
    cut nothing shown.
  - `prompt::VERSION` 5: every cached note is taken again.
- **A story for each part, as ReVision's chunk summary (2026-11-25, the
  account holder's ask).** ReVision's summaries read better because a day is
  written from each stretch's 3–6-sentence summary as well as its events;
  ours had only separate facts to rebuild the story from. The notes answer now
  starts with `story`, kept as a note of weight `story` (no ids, dated at the
  part's first day) so the cache, the merge and questions carry it unchanged.
  The merge never sees the stories; they go back in by day ahead of that day's
  notes. They take at most half the room of the final call (`STORIES_SHARE`):
  over that, some are left out evenly across the range, and the status says so,
  because a month's stories once left no room for the facts. The final prompt tells the summary as the stories do and cites only
  from the notes. Citations stay: Gemma still errs, and the source is how
  that is caught. `prompt::VERSION` 7. Not measured; judged on real chats.
- **A sweep on ЦМШ's last 12 hours (2026-11-26, the account holder's
  permission for that chat).** A catch-up Brief by topic, 485 messages,
  scored against a reading by Claude: 16 facts a catch-up should carry and 5
  traps. Fourteen runs; v0.156 run beside it as the baseline. What changed:
  - **A topic with a document is never quiet.** The reports topic is two
    messages a day, and was named on the "Ostale teme" line with both
    reports unread.
  - **The chat's words** (`tga_sum::words`, `tga_run::summary::WORDS`):
    `words.txt`, `TERM = meaning`, in the chat's folder and the one above;
    only the words a call's input uses are sent, matched across Cyrillic and
    Latin. Without them "KZM" was an election, "izborni kolačići" (v0.156),
    and a nickname became "Čelnik". Seeded from ReVision's Words.
  - **A reply to an older message carries it**: `(re #id, earlier: "name:
    text")`, 200 characters, never citable (`Row::re_text`). "Who holds it?"
    replied to a message before the window and was read as who holds the
    press conference; with the parent it reads right.
  - **Prompt rules, each from an error seen more than once:** Serbian letters
    only (Polish ż ł and a Czech ř appeared); citations in square brackets;
    a message's author is the name on its own line; a nickname or
    abbreviation not known stays as written; jokes and banter are minor and a
    sarcastic line is not a proposal; many reactions or a warning to the whole
    group matter; a published thing and how it was received is medium; a
    question is about what was said just before it; an uncited claim is left
    out; a Brief's bullet is one matter (three bullets went to one event).
  - **Not changed: temperature.** Notes at 0.5, 0.7 and 1.0, and the final
    text at 0.5 against 1.0, could not be told apart over these runs; an
    approval read off a long list (Arena TV) went wrong at both. Gemma's
    own 1.0 stays.
  - **Still wrong in most runs:** an accreditation question in one topic,
    answering a mailing-list exchange in another, is tied to an event earlier
    in its own topic — by-topic splitting removes the context. A banter topic
    still gets bullets. A photo's text was not read (the sweep ran no OCR).
  - `prompt::VERSION` 8.
- **The same over 24 hours (2026-11-26), against a fuller reading.** The
  reference (`target\sweep\baseline24.md`, not committed: it quotes the chat)
  was written with every photo looked at and every poll's payload read, so it
  knows what Gemma could not. Eight runs. What changed:
  - **A poll is on its line**: `[poll "question": answers, N voters]`
    (`tga_run::summary::poll_text`). A poll's row had no text at all, so the
    voting topic read as empty lines; "nevena filozofski student na kzm"
    was invisible. Added in the summary's rows, not `digest_row`, whose
    bytes the analyser's baseline holds.
  - **Notes at most 25, not 40**, and a run of jokes or reactions on one
    theme is one note: a chaotic evening came back as a note per joke, all
    `minor`, and the final call rightly dropped them.
  - **A Brief's bullet is one matter, spelled out**; one affair had taken
    all six bullets of the busiest topic.
  - **The chat's words decide nicknames**: "saja" (Saičić) and "Utisak"
    (the TV show) were what Gemma lacked to read the evening's leak and an
    accepted invitation.
  - **Still wrong:** a fact named only in another topic ("ETF raspisao":
    "@etf objavio vec???" read as the faculty calling the elections) is
    the by-topic split again.
- **Photos and speech, as ReVision (2026-11-27).** The sweep above first
  ran without the OCR, which a summary never should: the press leak of the
  candidate (#88909) is a screenshot. With it, both runs lead the Spam topic
  with it. Speech is now heard too: **`tga_sum::speech` runs ReVision's
  Whisper** (the account holder's choice — `whisper-large-v3` in
  `<models>\..\tools\whisper-venv`, its `lib/whisper_run.py` carried
  unchanged as `whisper_run.py`), after the photos and before Gemma, on the
  same switch, kept in `cache\speech.json`. A recording lands in
  `Row::speech_text` and on the line as `[speech: …]`, cut at
  `lines::SPEECH_CHARS` = 5,000. Not yet ReVision's whole pass: no Serbian
  fine-tune stitched in, no speaker labels. A recording over the export's
  size limit is never stored, and is said as not downloaded.
- **One glossary with ReVision (2026-11-28).** A summary, a catch-up and a
  question read ReVision's words for the chat (its Blokade project: 80
  abbreviations, 11 senders) and then the chat's own `words.txt` beside the
  export, which holds only what ReVision lacks; the first to define a word
  wins. The question box had no glossary before. Then, on the same
  24-hour window (14 runs, a–r), prompt `VERSION` 9:
  - **An `@name` is an account**: "@etf objavio vec???" made "ETF raspisao
    izbore" in 9 of 10 runs; 1 of 4 after.
  - **Something the group agreed to do together is at least `medium`**,
    even as a joke: the evening's decoy-candidate posting now reaches the
    notes as `medium` — and still loses to the day's dispute in a
    six-bullet Brief, in every run.
  - **A Brief's bullet checks the earlier ones** for the same proposal or
    dispute, and a later matter is not crowded out: the dispute took 2
    bullets in one run, 4 in the other.
  - **A bold line after the bullets ends the answer** (`Bullets`): Gemma
    once began a second summary there.
  - **A poll without counts says "result not shown"**, and each poll is its
    own vote. Still folded into the vote before it when a topic is small
    enough to read in one call.
- **Then the rest (2026-11-28, `VERSION` 10, runs s–v):**
  - **Speech is ReVision's whole pass**: the Serbian Whisper's second
    version, stitched by Gemma with its `speech_merge` prompt ("kresim se"
    became "krećem se"), and pyannote's speaker marks `S1: ` (its
    `diarize_run.py`, carried as `diarize_run.py`). A transcript is kept
    under the setup that made it (`Whisper::setup`), so installing the
    Serbian model or the speakers makes it again.
  - **A topic read in more than 3 parts gets 8 bullets**, not 6
    (`BUSY_BULLETS`): a seven-part day did not fit.
  - **A poll is a matter of its own** in a Brief: the Nevena poll, in no
    run before, in 3 of 4.
  - **A demand is not its result; a candidate proposed to a body holds no
    post in it**: Filološki "povukao" 0 of 4 (was 3 of 4).
  - **A bullet given twice, word for word, is given once** (`Bullets`).
  - **Other alphabets' letters become Serbian ones** in a Serbian text
    ("Jasmiła"), as it streams.
  - **Still wrong:** the evening's decoy-candidate posting stays a
    `minor` note and out of every Brief; "ETF raspisao" in 2 of 4; notes
    are now and then written in English, which the summary does not show.
- **Other topics as context, organisations, citations (2026-12-08,
  `VERSION` 11, runs w–z and 25a–d on the same window):**
  - **Topics are written quietest first, and one read from notes reads the
    others' finished sections first** (`elsewhere`, citations taken out, at
    most 6,000 characters), shown busiest first as before. The reports
    topic says Čupić called the elections; General only argues about it.
    Given to every topic (w–z), "ETF raspisao" fell to 0 of 4, but a topic
    read whole retold the others' matters and lost its own (Bakić/Utisak 0
    of 4); given only to a topic read from notes (25a–d): "ETF raspisao" 1
    of 4, Utisak 4 of 4, and the decoy-candidate posting in a Brief for the
    first time (1 of 4). The rest moved within what four runs can tell.
  - **The notes prompt says the story and notes are in the summary's
    language**: other scripts' letters in 0 of 4 (Devanagari and Ethiopic
    in 2 of 4 before).
  - **Organisations are words**: each 3+ letter short name in ReVision's
    `organisations.csv` (its project's, and People's beside the export),
    after the glossaries, so "ETF" and a sender's "PMF" read as faculties.
    Two-letter ones are not: "pa" is a word.
  - **Citations in other shapes are checked** (`cite::loose`, on the saved
    text): `{#1}`, `[<1]`, a bare `#1, #2` run after a sentence when one id
    was given, and `[88800, 88863]` with one id never given (five digits or
    more, which no year is). In 4 of 8 runs they reached the reader as
    plain text, unchecked. Runs 26a–d, with it: a bullet without a
    checked citation in 1 of 4 (2 of 4 in 25a–d), and that one has no
    citation at all.
  - **Speech is an extra, like the photos**: a Whisper that dies or will
    not start keeps what it heard and the summary goes on; a stitching
    error keeps the plain transcript. The runners start isolated (`-I -X
    utf8`). Every wait has a limit (10 minutes to load, 60 a recording) and
    answers Stop; one recording is in memory at a time and each transcript is
    kept as it is heard; what a killed run left in the temp folder is cleared
    by the next. Speaker marks checked on two senders' voice messages joined
    into one file: `S1` at 0 s, `S2` at 29.1 s (the join at 29.4 s).
- **ReVision's server is reported, and can be stopped (2026-10-15, the
  account holder's ask).** While the view is open and nothing of ours is on
  the port, it looks every 5 s at who listens there (`tt-app/src/holder.rs`:
  `GetExtendedTcpTable`'s owning PID, `QueryFullProcessImageNameW`, `/props`)
  and says so under the form: whose (ReVision's by its `ReVision-data` path),
  which model, and what it costs — photos unread with Gemma, no summary at all
  with another model. **Stop it**, pressed twice, ends the process; only a
  `llama-server.exe`, re-checked by PID and path first. A run never stops it:
  it skips the photos, says so, and the finished status counts them.

## Catch up (2026-10-16)

The account holder's ask: "just be quickly informed what was going on in the
groups". Whole-chat summaries and event extraction are ReVision's job; this
view now opens on **Catch up**, and the single-chat form is its second page,
**One chat**.

- **Which chats:** the Analysis view's databases (a folder export records no
  updates). *Every chat with news*, or the ones *Ticked* on the left
  (`catchup_auto`, `catchup_chosen`). The list shows what is new in each,
  counted from the database's indexes on a worker before the model is
  involved (`tga_run::catchup::survey`), and a box on every row saying
  whether a press would write it. Ticking a row under *Every chat with news*
  switches to *Ticked*, starting from what it had picked.
- **Which days:** *Since last* (the default), *Today*, *3 days*, *7 days*, or
  *Dates*. Remembered (`catchup_days`), except a range of dates.
- **"Since last" is counted in database updates, by day.** Every sync is a
  `runs` row, and every message it adds carries the run's stamp as
  `first_seen` (`Store::last_update`, `Store::added_by_updates`). A chat's
  bookmark is the stamp of the newest finished update its last saved catch-up
  covered, kept per chat id in `<chat folder>\analysis\summaries\caught-up.json`
  as `{"through": stamp, "at": unix}` (reading a database writes nothing into
  it). `at` is what the page's "since the last catch-up, 2 days ago" reads —
  the newest across the chats. The next catch-up reads the
  messages added since, as **whole days**: every message on a day that had
  something new, so a new message is read beside what was said around it.
  A clock time would lose what a late sync brings in. An edit is not news:
  a message belongs to the update that first stored it. A chat never caught up
  starts at the last `FIRST_DAYS` (3) days. A run still going is left out.
- **Only a saved, whole summary moves the bookmark**; a chat that failed, or
  whose summary lacks a part the model never answered for, is read again next
  time. "Nothing new" moves it too: the updates were read. What a summary
  lacks — parts, an ending, photos, recordings — is said under its card in
  One chat's words (`summary::missing`), and kept in the record.
- **One shape for every chat: `Length::Brief`** — one bold line with the
  gist, then 2–6 cited bullets, most important first. *Forums* is one switch
  for the run: *Whole chat* or *Topic by topic* (`catchup_by_topic`), a
  brief per topic with no overview above them.
- **Two passes.** Every chat's days are read first, with their photos through
  the OCR; then Gemma writes each in turn, busiest first, each card filling in
  as it is written. Per chat, the card would load both models once each.
- **Saved twice over:** each chat's brief beside it, as any summary
  (`<days>_brief_<lang>.md`), and the run as a record in
  `<Analysis folder>\Catch-ups\<when>.json`, listed in the *Earlier
  catch-ups* menu in the page's heading and reopened as its cards.
- **Ask about these days** on a card opens One chat on that chat and days,
  with the brief shown and the question box under it.
- **The language is a setting** (Settings › Summaries › Language), shared by
  both pages, rather than a choice on the form.
- Not done: a catch-up does not sync first; syncing stays the exporter's step.
- **The two pages are one layout**: the same list (filter, rows, saved
  things at the foot), the same form rows with one label column
  (`summaries::form_row`), the same summary line and the same card
  (`summaries::card`). One chat's Days row is *24 hours · 1 day · 7 days ·
  30 days · Dates*; From and To show only under Dates, as on Catch up.
- **"24 hours" is the 24 hours before the chat's last message**, not before
  now (`Chat::last_hours`), so a chat that went quiet yesterday still has a
  last day to read. The one range counted in hours: it filters on
  `Msg::unix` (`Options::after`) inside the calendar days it covers, and is
  saved as `<end YYYY-MM-DD_HHMM>_24h_…md`. On both pages (*24 h*; it took
  Catch up's *Today*, so the row fits the window's floor, and a remembered
  Today opens on it). On Catch up it decides what is **read**, not which
  chats: every chat has a last 24 hours, so "every chat with news" still
  means news since the last catch-up (`News::fresh`), and a saved 24-hour
  brief moves the bookmark when those hours hold everything added since it:
  older days nobody has read stay news. A card remembers its hours
  (`Card::after`), so *Ask about these days* opens One chat on 24 h.
- **Where the span counts from is a tick box**, under the Days row of both
  pages: *From each chat's last message, not from now* (`summary_from_last`,
  on by default; 2026-10-16, the account holder's ask). It used to be
  implicit and the pages disagreed — One chat counted every span from the
  last message, Catch up counted 3 and 7 days from today. Now *24 h* and *N
  days* both follow the box on both pages; *Since last* and *Dates* ignore it
  and grey it out. Ticked, Catch up picks chats by news since the last
  catch-up (as for *Since last*) and, when it saves, moves the bookmark if the
  span holds everything added since it; a chat never caught up is picked if
  its own span has anything. Unticked, the span is the calendar's
  (`summary::clock_hours`, `Days::window(today)`): chats are picked by whether
  they said anything in it, and the bookmark stays put.

## Decided (2026-10-14)

| question | answer |
|---|---|
| where it lives | **its own rail view**, "Summaries" |
| output language | **chosen per summary**: Serbian (Latin, ekavian) / English / same as the chat; remembered |
| the model server | **attach, else start its own**: use a Gemma already on the port (ReVision's included); if none, start ReVision's `llama-server` on ReVision's Gemma (or what Settings names) and unload it after 2 min idle; never stop a server it did not start |
| length | **Short** (one paragraph) · **Detailed** (prose, one theme per paragraph, most important first) · **Sections** (Key events, Decisions, Plans & deadlines, Disagreements, Open questions, bullets) |
| scope | **Whole group** or **By topic** (forums only); a single topic can also be picked |

## The view

```
┌ Chats ───────────────┐┌ KRGM ─────────────────────────────────────┐
│ ▸ KRGM               ││ From [2024-12-01]  To [2024-12-07]        │
│   RGZM               ││ [Yesterday] [Last 7 days] [This month]    │
│   UA KOLAB           ││ Length  ( Short | Detailed | Sections )   │
│ ──────────────────── ││ Scope   ( Whole group | By topic ) [topic]│
│ Saved                ││ Language ( Serbian | English | As chat )  │
│  1–7 Dec · Detailed  ││ 3,412 messages · ~96K tokens · 5 parts    │
│  2 Dec · Short       ││ [ Summarise ]                             │
│                      ││ ───────────────────────────────────────── │
│                      ││ Part 3 of 5 · 41 tok/s                    │
│                      ││ The week opened with … [#18234] …         │
│                      ││ [Copy] [Save]                       Redo  │
└──────────────────────┘└───────────────────────────────────────────┘
```

- **Chats** are the databases in the Analysis folder, `tga_run::refresh::library`;
  **Saved** lists the selected chat's `analysis\summaries\*.md`, newest first.
- The count, token estimate and part count update as the range changes, **before
  the model is involved**, so a month of a 300k-message chat is never a surprise.
- Text streams in as the final call writes it. A citation `[#id]` opens the
  Viewer on that message (`viewer_open(db, Some(id))`); ids outside the range are
  dropped before display.
- Two databases loose in one folder share its `analysis`, so there a summary's
  name ends in its chat's id (`…_chat-<id>.md`, `Chat::summary_path`). One
  saved before that under the plain name is still found, by the chat its
  header names.
- **Save** writes `<chat folder>\analysis\summaries\<from>_<to>_<mode>.md`, with a
  header: chat, range, scope, length, language, model file, message count, when
  written. Opening a range already saved shows it at once, with **Redo**.

## The pipeline

**Input is the digest.** `tga_run::cli::digest_rows` already turns an export
into model-facing rows (id, time, topic, who, text, reply, media, document
text) with the report's own names. Filter by `Msg::when` (wall clock: a day is
a calendar day), `from 00:00` to `to 23:59` inclusive, and topic; read
attachments only for messages in range.

**One line per message**, a header at each day:

```
== 2024-12-02 (Mon) ==
#18234 09:14 Ana: …
#18240 09:20 Marko (re #18234): … [photo]
#18251 10:02 Ana: [document "Zapisnik 01.12.docx", dated 2024-12-01 (filename): …the whole text…]
```

Gemma already reads this shape in ReVision.

**Fitting 32K of context.** Token counts come from the server's `/tokenize`, so
cuts are exact. Budget per call: context − system prompt − answer reserve
(Short 600, Detailed/Sections 2,500).

1. Fits in one call: one call.
2. Does not: **map-reduce.** Cut parts at day boundaries, or at the longest quiet
   gap inside a day that is too big alone; never inside a message. Each part →
   **notes**: JSON-schema'd facts, each with its message ids, capped with
   `maxItems` (Gemma loops in id lists without caps). Then one final call writes
   the Short/Detailed/Sections text from the notes, streamed.
3. Too many notes for one call: merge them in tiers first.

**By topic** runs that once per topic. Topics under a handful of messages in
range fold into one "other topics" line; Detailed and Sections get a short
overview on top.

**Documents** (2026-10-17, the account holder's ask: a summary said only that
someone presented a document). Below the summary, under `## Documents`, every
document whose text was read in the range gets a call of its own
(`prompt::document`, `DOCUMENT_ANSWER` = 4,000): one paragraph that stands
alone, then a thorough explanation in the document's order, and **every** item
put to a vote or a decision as a numbered list, none skipped or merged. A
document too long to fit beside that answer is read from its beginning, and
its heading says so. The same text posted twice is explained once; documents
with no text (not downloaded, scanned) are named on one line. Explanations are
cached like notes. Not in a catch-up's Brief, which stays a few lines.

**Sampling:** Gemma's own (temperature 1.0, top_k 64, top_p 0.95), thinking
off. A note answer that is not valid JSON is retried (three attempts, as
ReVision's `run_local.py`).

**Cache:** each part's notes are stored under a hash of the part's rendered
text + prompt version + model file, in `<chat folder>\analysis\summaries\cache\`.
A sync that changes a message changes only its part's hash; overlapping ranges
reuse each other's parts.

## The model server

Settings › Summaries: the models folder and the model (a dropdown of the
folder's). Settings › Advanced: `llama-server.exe` (blank: the one in the folder), port (8080),
arguments, idle unload (2 min). See `docs/MODELS.md` for what goes in the
folder.

On Summarise:

| on the port | then |
|---|---|
| healthy, serving a Gemma or the chosen file (`/props` names the model) | use it; never stop it |
| healthy, serving something else (e.g. another program's OCR model) | say which, do nothing |
| nothing | start ours (`CREATE_NO_WINDOW`, absolute path, output to `llama-server.log` beside `tgx.log`), wait for `/health` with a timeout, show "Starting Gemma…" |

With nothing on the port and no model or no `llama-server.exe` to start, the
buttons are off and a line says which is missing.

Ours stops after the idle time, when the port in Settings changes, and when the
program ends, however it ends (a Windows job object holds it). Gemma takes 15.1 GB
of the 16 GB card; desktop apps holding GPU memory push it to RAM and make it
~2.5× slower. The status line shows tokens/s so that is visible, and the view
says to close apps rather than changing the context size.

## Privacy

- **Loopback only.** The client refuses any host but `127.0.0.1`, `localhost`,
  `::1`. Chat text never leaves the machine. CLAUDE.md's "the analyser never
  touches the network" becomes exactly that sentence.
- **Read linked pages is the exception, and only outward.** With it on,
  `tga-links` requests the pages the messages linked: each site learns that
  this machine opened the link, and nothing else — no chat text is sent. Off
  by default.
- `tgx.log` gets counts, parts, token figures and timings, **never text** — held
  by a test, like `a_detail_line_never_carries_the_message_text`.
- Summaries sit beside the database in `Exports\`, which already carries the
  same conversation; they inherit its `.gitignore` line.
- Live checks by Claude look at timings and counts only, not at summaries or
  messages, unless the account holder approves a specific chat.

## Layering

```
tga-sum      prompts, line rendering, cutting, notes/final calls, the cache,
             a loopback HTTP client on std::net (no new dependency), and the
             llama-server lifecycle. Depends on tga-notes (Row) only.
             MUST NOT depend on tga-read, tga-db, tga-docs, grammers-* or a toolkit.
tga-links    the linked pages: find, clean, fetch, keep. ureq on SChannel,
             dom_smoothie. Only tga-run depends on it.
tga-run      summary.rs: load the chat, build and filter rows, drive tga-sum,
             report Progress over mpsc + Wake (the Analysis view's pattern).
tt-app       shell/summaries.rs: the rail view.
```

`layering.rs` gains the `tga-sum` rules; no `tgx-*` crate reaches it.

**CLI**, for judging prompts before any UI and for agents:

```
TelegramTools summarise <db> --from 2024-12-01 --to 2024-12-07
        [--short|--detailed|--sections] [--by-topic] [--topic T]
        [--lang sr|en|chat] [--out P]
```

## Phases

| # | what | checked by |
|---|---|---|
| 1 | `tga-sum` core + `summarise` CLI (attach-only) | unit tests: range edges, cutting, budget, citation check, cache key; a fake llama-server in-test (`TcpListener`, canned `/tokenize` and SSE) runs the whole pipeline without a GPU, including bad JSON, timeout, cancel; then **the user judges quality** on a real chat and the prompts are tuned |
| 2 | server start / idle unload / Settings fields | fake-server tests; one live start and stop |
| 3 | the rail view: picker, estimate, progress, streaming, citations into the Viewer, Copy/Save, saved list, cache | `save.bat test`; the user tries it |
| 4 | CLAUDE.md, `docs/AI.md`, layering rules | — |

Prompt quality is the real risk, which is why phase 1 has no window.

## To measure early

- `tga_db::load` reads the whole chat. Time it on KRGM (333,582 messages); if it
  is seconds, keep the loaded export between summaries of the same chat, and if
  it is worse, add a date-bounded read.
- Gemma's real throughput here: prefill and generation tok/s per part, to make
  the estimate line honest.
