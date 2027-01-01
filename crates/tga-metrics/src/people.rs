//! Who talked, how much, and where.
//!
//! One row per identity, never per name — see [`crate::identity`]. Two counts
//! are kept apart on purpose and must not be added together:
//!
//! * **messages** is what somebody sent.
//! * **votes** is reactions they *gave*, and it is a floor rather than a
//!   total. Telegram names at most three reactors per message unless the
//!   export asked for the full list, and it never names anyone who reacted
//!   anonymously. The report says so wherever this number appears; presenting
//!   it as a total would be a wrong number that looks right.

use std::collections::{BTreeMap, HashMap};

use chrono::Timelike;
use tga_read::Export;
use tga_stats::{People as PeopleStats, Person};

use crate::identity::People;
use crate::util::{round1, stamp_minutes};

#[derive(Default)]
struct Row {
    key: String,
    name: String,
    aliases: Vec<String>,
    role: String,
    joined: Option<String>,
    messages: i64,
    words: i64,
    chars: i64,
    media: i64,
    forwards: i64,
    replies: i64,
    edited: i64,
    reactions_received: i64,
    reacted_messages: i64,
    votes_given: i64,
    first: Option<String>,
    last: Option<String>,
    by_topic: HashMap<usize, i64>,
    hours: [i64; 24],
    silent: bool,
    /// All three come from the member list and from nowhere else — a message
    /// never carries the sender's handle, only their display name at the time.
    username: String,
    bot: bool,
    listed: bool,
}

impl Row {
    fn into_person(self, total_msgs: usize) -> Person {
        Person {
            avg_words: if self.messages > 0 {
                round1(self.words as f64 / self.messages as f64)
            } else {
                0.0
            },
            share: if total_msgs > 0 {
                self.messages as f64 / total_msgs as f64
            } else {
                0.0
            },
            by_topic: self
                .by_topic
                .iter()
                .map(|(index, n)| (index.to_string(), *n))
                .collect::<BTreeMap<_, _>>(),
            key: self.key,
            name: self.name,
            aliases: self.aliases,
            role: self.role,
            joined: self.joined,
            messages: self.messages,
            words: self.words,
            chars: self.chars,
            media: self.media,
            forwards: self.forwards,
            replies: self.replies,
            edited: self.edited,
            reactions_received: self.reactions_received,
            reacted_messages: self.reacted_messages,
            votes_given: self.votes_given,
            first: self.first,
            last: self.last,
            hours: self.hours,
            // Only ever set on a row that came from the member list, and it is
            // skipped when false rather than written -- see `Person`.
            silent: self.silent,
            username: self.username,
            bot: self.bot,
            listed: self.listed,
        }
    }
}

pub fn compute(export: &Export, people: &People) -> PeopleStats {
    let msgs: Vec<_> = export.said().collect();

    // Insertion-ordered, because the final sort is stable and first-seen order
    // is what breaks a tie on (messages, name).
    let mut order: Vec<String> = Vec::new();
    let mut rows: HashMap<String, Row> = HashMap::new();

    macro_rules! row {
        ($key:expr) => {{
            let key: String = $key;
            rows.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                let person = people.get(&key);
                Row {
                    key: key.clone(),
                    name: person.label().to_string(),
                    aliases: person.aliases.clone(),
                    role: person.role.clone(),
                    joined: person
                        .joined
                        .map(|j| j.format("%Y-%m-%dT%H:%M:%S").to_string()),
                    ..Default::default()
                }
            })
        }};
    }

    for msg in &msgs {
        let key = people.key_of(msg);
        if key.is_empty() {
            continue;
        }
        let entry = row!(key);
        entry.messages += 1;
        entry.words += msg.words as i64;
        entry.chars += msg.chars as i64;
        *entry.by_topic.entry(msg.topic).or_default() += 1;
        entry.hours[msg.when.hour() as usize] += 1;
        if !msg.media.is_empty() {
            entry.media += 1;
        }
        if !msg.forward_from.is_empty() || !msg.forward_id.is_empty() {
            entry.forwards += 1;
        }
        if msg.reply_to.is_some() {
            entry.replies += 1;
        }
        if msg.edited {
            entry.edited += 1;
        }
        if !msg.reactions.is_empty() {
            entry.reacted_messages += 1;
            entry.reactions_received += msg.reaction_total();
        }
        let stamp = stamp_minutes(&msg.when);
        if entry.first.is_none() {
            entry.first = Some(stamp.clone());
        }
        entry.last = Some(stamp);
    }

    let mut named_votes = 0i64;
    for msg in &msgs {
        for reaction in &msg.reactions {
            named_votes += reaction.named.len() as i64;
            for voter in &reaction.named {
                row!(voter.clone()).votes_given += 1;
            }
        }
    }

    let total_votes: i64 = msgs.iter().map(|m| m.reaction_total()).sum();

    // Somebody the roster knows about who never appears in the history. Worth
    // naming: in a group of 43 with 18 lurkers, "43 members" and "25 people
    // talked" are both true and only one of them describes the conversation.
    for person in people.iter() {
        if person.silent && !rows.contains_key(&person.key) {
            row!(person.key.clone()).silent = true;
        }
    }

    // The handle and the bot flag exist only on the member list -- a message
    // carries the sender's display name at the time and never their `@handle`.
    // Stamped after the loop above so a roster entry for somebody who *did*
    // post lands on their existing row rather than making a second one. Those
    // who left the list keep both and are not listed.
    let current = export.roster.iter().map(|m| (m, true));
    let past = export.past_members.iter().map(|m| (m, false));
    for (member, listed) in current.chain(past) {
        let row = row!(member.key.clone());
        row.username = member.username.clone();
        row.bot = member.bot;
        row.listed = listed;
    }

    let mut ranked: Vec<Row> = order
        .iter()
        .map(|key| rows.remove(key).expect("row exists"))
        .collect();
    ranked.sort_by(|a, b| {
        b.messages
            .cmp(&a.messages)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let speakers: Vec<&Row> = ranked.iter().filter(|r| r.messages > 0).collect();
    let speaker_count = speakers.len();
    // The overlap between the member list and the history, counted against the
    // roster rather than against the rows so a key listed twice cannot inflate
    // it. This is the number that says whether the two describe the same group.
    let members_who_spoke = {
        let spoke: std::collections::HashSet<&str> =
            speakers.iter().map(|r| r.key.as_str()).collect();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        export
            .roster
            .iter()
            .filter(|m| seen.insert(m.key.as_str()) && spoke.contains(m.key.as_str()))
            .count()
    };
    // Who never posted, split by whether the member list has them. The People
    // section points at the Members table for the first, and that table lists
    // the member list and nothing else; a reactor who left before the export
    // was counted here and then appeared nowhere it pointed.
    let silent_members = ranked
        .iter()
        .filter(|r| r.messages == 0 && r.listed)
        .count();
    let quiet_unlisted = ranked
        .iter()
        .filter(|r| r.messages == 0 && !r.listed)
        .count();
    // What share of the conversation the loudest few carry. A single number
    // for "is this a group or a broadcast".
    let top3: i64 = speakers.iter().take(3).map(|r| r.messages).sum();

    let total = msgs.len();
    let top3_share = if total > 0 {
        top3 as f64 / total as f64
    } else {
        0.0
    };

    PeopleStats {
        rows: ranked
            .into_iter()
            .map(|r| r.into_person(total))
            .collect::<Vec<_>>(),
        speakers: speaker_count,
        known_members: export.roster.len(),
        roster_complete: export.roster_complete,
        roster_capped: export.roster_capped,
        members_who_spoke,
        silent_members,
        quiet_unlisted,
        total_messages: total,
        top3_share,
        votes_named: named_votes,
        votes_total: total_votes,
        votes_anonymous: (total_votes - named_votes).max(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{at, export, member, msg, reaction};

    fn run(export: &Export) -> PeopleStats {
        compute(export, &People::new(export))
    }

    /// user1 posts and is reacted to by user2, who is on the member list and
    /// never posts, and by user9, who is on neither.
    fn reacted() -> Export {
        let mut said = msg(1, "user1", at(1, 10, 0), None);
        said.reactions.push(reaction(3, &["user2", "user9"]));
        export(vec![said])
    }

    #[test]
    fn a_reactor_off_the_member_list_is_not_a_silent_member() {
        // The People section sends the reader to the Members table for every
        // silent member, and that table lists the member list alone.
        let mut export = reacted();
        export.roster = vec![member("user1", "Ana"), member("user2", "Bob")];
        let out = run(&export);
        assert_eq!(out.speakers, 1);
        assert_eq!(out.members_who_spoke, 1);
        assert_eq!(out.silent_members, 1, "Bob, who is listed");
        assert_eq!(out.quiet_unlisted, 1, "user9, who is not");
        assert_eq!(out.rows.len(), 3);
    }

    #[test]
    fn somebody_who_left_the_list_is_a_person_and_not_a_member() {
        let mut export = reacted();
        export.roster = vec![member("user2", "Bob")];
        export.past_members = vec![member("user1", "Ana"), member("user5", "Cveta")];
        export.past_members[0].username = "ana".into();
        let out = run(&export);
        assert_eq!(out.known_members, 1);
        assert_eq!(out.members_who_spoke, 0, "Ana posted, and then left");
        assert_eq!(out.silent_members, 1, "Bob");
        assert_eq!(out.quiet_unlisted, 2, "user9 and Cveta");
        let ana = out.rows.iter().find(|r| r.key == "user1").expect("a row");
        assert_eq!((ana.name.as_str(), ana.username.as_str()), ("Ana", "ana"));
        assert!(!ana.listed);
    }

    #[test]
    fn with_no_member_list_everybody_quiet_is_unlisted() {
        let out = run(&reacted());
        assert_eq!(out.silent_members, 0);
        assert_eq!(out.quiet_unlisted, 2);
    }

    #[test]
    fn reactions_given_are_a_floor_and_the_rest_are_anonymous() {
        let out = run(&reacted());
        assert_eq!(out.votes_named, 2);
        assert_eq!(out.votes_total, 3);
        assert_eq!(out.votes_anonymous, 1);
        let bob = out.rows.iter().find(|r| r.key == "user2").expect("a row");
        assert_eq!((bob.messages, bob.votes_given), (0, 1));
    }

    #[test]
    fn rows_rank_on_messages_then_name_and_the_loudest_three_carry_a_share() {
        let export = export(vec![
            msg(1, "user2", at(1, 10, 0), None),
            msg(2, "user1", at(1, 10, 1), None),
            msg(3, "user3", at(1, 10, 2), None),
            msg(4, "user3", at(1, 10, 3), None),
            msg(5, "user4", at(1, 10, 4), None),
        ]);
        let out = run(&export);
        let order: Vec<&str> = out.rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(order, ["user3", "user1", "user2", "user4"]);
        assert_eq!(out.top3_share, 4.0 / 5.0);
    }
}
