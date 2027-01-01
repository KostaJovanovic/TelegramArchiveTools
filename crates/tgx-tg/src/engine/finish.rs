//! Ending an export: draining every topic's output, and writing the index
//! page they all link back to.
//!
//! **Closing drains.** The JSON is streamed, so a run abandoned without
//! `close()` leaves a file that is not truncated but *zero bytes*.

use super::*;

impl<'a> ChatExporter<'a> {
    /// **Closing drains.** Every path that can end an export comes through
    /// here, once, from [`Self::run`]: the JSON is streamed, so an abandoned
    /// output is a *zero-byte* file, not a truncated one.
    ///
    /// **The database commits here too**, for the same reason the outputs close
    /// here: this is the one place every exit comes through. Unlike `Output`,
    /// the store has no `Drop` backstop that could cover a miss — a `Drop`
    /// cannot await — so "no exit can forget it" has to be structural. The
    /// commit runs **first**, before anything that can fail, and its failure is
    /// handed back rather than logged: on a run that otherwise finished it is
    /// the run failing, and only `run` knows which kind of exit this is.
    pub(super) async fn close_all(
        &self,
        state: &mut RunState,
        root: Option<&Path>,
        chat: &ChatInfo,
        topics: &[Topic],
        progress: ProgressFn<'_>,
    ) -> Result<(), tgx_archive::Error> {
        let committed = match &self.store {
            Some(store) => {
                progress(Progress::Stage(Stage::Committing));
                let started = std::time::Instant::now();
                let committed = store.commit_batch().await;
                // Said only when it was long enough to wonder about: sixty
                // chats of an Update databases would otherwise each add a line
                // reading 0.0s.
                let secs = started.elapsed().as_secs_f64();
                if secs >= 2.0 {
                    progress(Progress::Log(format!("database: committed in {secs:.1}s")));
                }
                committed
            }
            None => Ok(()),
        };
        let RunState {
            sinks,
            result,
            split,
            ..
        } = state;
        let split = *split;

        let mut written: HashMap<i64, usize> = HashMap::new();
        let mut ids: Vec<i64> = sinks.keys().copied().collect();
        ids.sort();
        for id in ids {
            let Some(sink) = sinks.get_mut(&id) else {
                continue;
            };
            // **The sink's own tally when there is no `Output` to ask.** A
            // database-only run still has a per-topic count to report; it is
            // just not the number of messages a file received.
            let n = match sink.output.as_mut() {
                Some(out) => {
                    let n = out.count();
                    if let Err(e) = out.close() {
                        progress(Progress::Log(format!("closing {}: {e}", sink.title)));
                    }
                    n
                }
                None => sink.stored,
            };
            if n == 0 {
                // Topics with no messages are skipped rather than producing
                // empty folders; the count is reported when the job finishes.
                result.empty_topics += 1;
                // **Only a topic subfolder.** When the chat is not split by
                // topic, `Output::new` was handed `root` itself, so
                // `sink.dir == root` — and pruning it deleted the whole chat
                // directory, taking `participants.json` (written before the
                // read) with it and releasing the `unique_dir` reservation. An
                // empty chat should leave an empty export, not no export.
                //
                // Nothing to prune at all without a folder: the scratch tree a
                // database-only run downloads into is removed wholesale by its
                // `ScratchTree` guard.
                if let Some(root) = root {
                    if sink.dir != root {
                        let _ = std::fs::remove_dir_all(&sink.dir);
                    }
                }
            } else {
                result.topics += 1;
                written.insert(id, n);
                progress(Progress::Topic {
                    title: sink.title.clone(),
                    messages: n,
                });
            }
            if let Some(out) = sink.output.as_ref() {
                for name in out.degraded.names() {
                    if !result.degraded.contains(&name) {
                        result.degraded.push(name);
                    }
                }
            }
        }

        // **The page every topic page links back to.** Each one opens with
        // `<a href="../export_results.html">`, and nothing ever wrote that
        // file — verified on a real export, where all nine pages carried the
        // link and the target was absent. The link comes from the same `split`
        // branch that sets `back_href`, so the two cannot drift apart.
        if let (true, Some(root)) = (split, root) {
            if let Err(e) = Self::write_index(root, chat, topics, &self.names, &written, result) {
                progress(Progress::Log(format!("writing the index: {e}")));
            }
        }
        committed
    }

    pub(super) fn write_index(
        root: &Path,
        chat: &ChatInfo,
        topics: &[Topic],
        names: &NameBook,
        written: &HashMap<i64, usize>,
        result: &ExportResult,
    ) -> std::io::Result<()> {
        // Only topics that produced a folder: an empty one had its directory
        // removed above, so listing it would be the same dead link again.
        let entries: Vec<tgx_html::index::IndexEntry> = topics
            .iter()
            .filter_map(|t| {
                let messages = *written.get(&t.id)?;
                let head = topic_head(t);
                Some(tgx_html::index::IndexEntry {
                    href: format!("{}/messages.html", t.dirname()),
                    title: t.title.clone(),
                    initials: tgx_format::peer::initials_from_title(&t.title).unwrap_or_default(),
                    colour: tgx_html::userpic::userpic_class(&t.id.to_string(), None),
                    detail: topic_state(&head),
                    subname: topic_origin(&head, names.get(&t.created_by)),
                    messages,
                })
            })
            .collect();

        let mut parts = vec![
            tgx_html::index::plural(entries.len(), "topic"),
            tgx_html::index::plural(result.messages, "message"),
        ];
        if result.members > 0 {
            parts.push(tgx_html::index::plural(result.members, "member"));
        }
        // See `ExportResult::has_invite_link` for why the link itself does not
        // come with it.
        let about = result
            .has_invite_link
            .then_some("Invite link: [INVITE LINK] — redacted here, kept in result.json");
        tgx_html::index::write_index(root, &chat.title, &parts.join(", "), about, &entries)
    }
}

/// A topic's state markers, joined — `pinned`, `closed`, `pinned, closed`.
///
/// **Every marker that applies, not the first one that does.** A `match` on
/// `(pinned, closed)` whose first arm was `(true, _)` reported a topic that was
/// both as merely pinned, which lost `closed` on the two topics in the reference
/// where both are true — and "closed" is the marker a reader needs, because it
/// is the one that explains why a topic stops. `IndexEntry::detail` has always
/// documented the joined form; nothing produced it.
///
/// Read off the head [`topic_head`] writes, which is also what a database
/// keeps, so the index of an unpacked one says the same.
pub(crate) fn topic_state(head: &Map<String, Value>) -> Option<String> {
    let marks: Vec<&str> = [
        ("topic_pinned", "pinned"),
        ("topic_closed", "closed"),
        ("topic_hidden", "hidden"),
    ]
    .into_iter()
    .filter(|(key, _)| head.get(*key).and_then(Value::as_bool) == Some(true))
    .map(|(_, mark)| mark)
    .collect();
    (!marks.is_empty()).then(|| marks.join(", "))
}

/// `opened by Ivana ETF, 14.12.2025` — or just the date, if we cannot name them.
///
/// `who` is the creator's name, empty when nobody has named them: that leaves
/// the date alone rather than `opened by ,`.
///
/// **A date from before Telegram is no date.** General carries none, and the
/// builds before [`topic_head`] knew that stored the epoch for it, so a forum's
/// index opened with `opened 1970-01-01`.
pub(crate) fn topic_origin(head: &Map<String, Value>, who: &str) -> Option<String> {
    let created = head.get("topic_created").and_then(Value::as_str)?;
    let date = created.get(..10).filter(|d| *d > "2000")?;
    Some(match who {
        "" => format!("opened {date}"),
        who => format!("opened by {who}, {date}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::UserFacts;

    fn state(t: &Topic) -> Option<String> {
        topic_state(&topic_head(t))
    }

    fn origin(t: &Topic, names: &NameBook) -> Option<String> {
        topic_origin(&topic_head(t), names.get(&t.created_by))
    }

    fn topic(pinned: bool, closed: bool) -> Topic {
        Topic {
            pinned,
            closed,
            created_by: PeerKey::user(7).to_string(),
            created_date: 1_765_000_000,
            ..Topic::general()
        }
    }

    #[test]
    fn a_topic_that_is_both_pinned_and_closed_says_both() {
        // The old `match` led with `(true, _)`, so `closed` was unreachable for
        // any pinned topic — and `closed` is the marker that explains why a
        // topic stops. Two topics in the reference are both.
        assert_eq!(state(&topic(true, true)).as_deref(), Some("pinned, closed"));
        assert_eq!(state(&topic(true, false)).as_deref(), Some("pinned"));
        assert_eq!(state(&topic(false, true)).as_deref(), Some("closed"));
        assert_eq!(state(&topic(false, false)), None);
    }

    #[test]
    fn a_topic_says_who_opened_it() {
        let mut names = NameBook::default();
        names.learn(UserFacts {
            id: 7,
            first: "Ivana",
            last: "ETF",
            ..UserFacts::default()
        });
        let line = origin(&topic(false, false), &names).expect("a date");
        assert!(line.starts_with("opened by Ivana ETF, "), "{line}");
    }

    #[test]
    fn an_unnamed_creator_leaves_the_date_alone() {
        // `created_by` is a peer key, so an unknown one must degrade to the
        // date rather than to `opened by , 06.12.2025`.
        let line = origin(&topic(false, false), &NameBook::default()).expect("a date");
        assert!(line.starts_with("opened "), "{line}");
        assert!(!line.contains("by"), "{line}");
    }

    #[test]
    fn a_topic_with_no_creation_date_renders_nothing() {
        // `Topic::general()` is synthesised, not listed, so it has no date.
        assert_eq!(origin(&Topic::general(), &NameBook::default()), None);
        // And a database an earlier build wrote may hold the epoch for it.
        let mut head = Map::new();
        head.insert("topic_created".into(), json!("1970-01-01T01:00:00"));
        assert_eq!(topic_origin(&head, ""), None);
    }
}
