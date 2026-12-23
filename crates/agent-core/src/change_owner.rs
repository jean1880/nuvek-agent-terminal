use std::collections::{BTreeSet, HashMap};

/// A stretch of time in milliseconds since the epoch, both ends included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub since: i64,
    pub until: i64,
}

impl Span {
    pub fn overlaps(self, other: Span) -> bool {
        self.since <= other.until && other.since <= self.until
    }
}

/// The files two snapshots taken around a turn found changed in a folder, all of them when `whole`, the first taken no sooner than `begun` and the second than `seen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub span: Span,
    pub begun: i64,
    pub seen: i64,
    pub whole: bool,
    pub paths: BTreeSet<String>,
}

/// What a thread with its workers, or every other thread, did in one folder, read whole from `known_since` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Party {
    pub turns: Vec<Span>,
    pub records: Vec<Recorded>,
    pub edits: HashMap<String, Vec<Span>>,
    pub known_since: i64,
}

impl Default for Party {
    fn default() -> Self {
        Self {
            turns: Vec::new(),
            records: Vec::new(),
            edits: HashMap::new(),
            known_since: i64::MIN,
        }
    }
}

/// What is known of who worked in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub own: Party,
    pub others: Party,
    pub alone_is_own: bool,
}

/// The stretch a diff covers, from when what others did can be in it, from when work in it is certain to be in the diff, and from when being alone in the folder makes its files the thread's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub since: i64,
    pub base: i64,
    pub until: i64,
    pub settled: i64,
    pub started: i64,
}

impl Range {
    /// Everything from `since` to now.
    pub fn from(since: i64) -> Self {
        Self {
            since,
            base: since,
            until: i64::MAX,
            settled: i64::MIN,
            started: since,
        }
    }

    /// The range, begun at the start of `party`'s turn that was running when it begins.
    pub fn from_turn_start(self, party: &Party) -> Self {
        let since = party
            .turns
            .iter()
            .copied()
            .chain(party.records.iter().map(|r| r.span))
            .filter(|t| t.since <= self.since && self.since <= t.until)
            .map(|t| t.since)
            .min()
            .unwrap_or(self.since);
        Self {
            since,
            started: self.started.min(since),
            ..self
        }
    }
}

/// Whose change a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Own,
    OwnAtLeast,
    Shared,
    Other,
    Uncertain,
}

impl Owner {
    /// Whether the thread itself changed the file.
    pub fn is_own(self) -> bool {
        matches!(self, Owner::Own | Owner::OwnAtLeast | Owner::Shared)
    }
}

/// How sure it is that a party's work is in a diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Sure {
    No,
    Maybe,
    Yes,
}

/// Decides whose change the file known by `names` (its path, and its old one when renamed) is.
pub fn owner(names: &[&str], range: Range, evidence: &Evidence) -> Owner {
    let (own, others) = (&evidence.own, &evidence.others);
    let mine = changed(names, range, own, others);
    let theirs = changed(names, range, others, own);
    match (mine, theirs) {
        (Sure::Yes, Sure::Yes) => Owner::Shared,
        (Sure::Yes, Sure::Maybe) => Owner::OwnAtLeast,
        (Sure::Yes, Sure::No) if explained(names, range, own, others) => Owner::Own,
        (Sure::Yes, Sure::No) => Owner::OwnAtLeast,
        (Sure::No, Sure::Yes) if range.base >= own.known_since => Owner::Other,
        (_, Sure::Yes | Sure::Maybe) => Owner::Uncertain,
        (_, Sure::No) => {
            let alone = evidence.alone_is_own
                && range.started.max(range.base) >= others.known_since
                && !worked(
                    others,
                    Span {
                        since: range.started,
                        until: range.until,
                    },
                );
            if alone {
                Owner::Own
            } else {
                Owner::Uncertain
            }
        }
    }
}

/// Whether `party` changed the file inside `range`: an edit named it, or a turn no rival's overlaps is recorded to have changed it.
fn changed(names: &[&str], range: Range, party: &Party, rivals: &Party) -> Sure {
    let sure = |since: i64, from: i64| {
        if since >= from {
            Sure::Yes
        } else {
            Sure::Maybe
        }
    };
    let edited = names
        .iter()
        .filter_map(|name| party.edits.get(*name))
        .flatten()
        .filter(|edit| (range.since..=range.until).contains(&edit.until))
        .map(|edit| sure(edit.since, range.settled))
        .max();
    let recorded = party
        .records
        .iter()
        .filter(|record| {
            record.seen >= range.since
                && record.begun.max(range.base) >= rivals.known_since
                && record.span.since <= range.until
                && names.iter().any(|name| record.paths.contains(*name))
                && !rivals.turns.iter().any(|turn| turn.overlaps(record.span))
        })
        .map(|record| sure(record.begun, range.settled.max(range.since)))
        .max();
    edited.max(recorded).unwrap_or(Sure::No)
}

const TURN_START_SLACK: i64 = 1_000;

/// Whether everything `others` did since the diff's base is known not to have changed the file, but for turns in which `own` edited it.
fn explained(names: &[&str], range: Range, own: &Party, others: &Party) -> bool {
    let span = Span {
        since: range.base,
        until: range.until,
    };
    let edited = |turn: Span| {
        names
            .iter()
            .filter_map(|name| own.edits.get(*name))
            .flatten()
            .any(|edit| edit.overlaps(turn))
    };
    let left_alone = |turn: Span| {
        others.records.iter().any(|record| {
            record.span.since <= turn.since.saturating_add(TURN_START_SLACK)
                && record.span.until >= turn.until
                && (record.seen < range.base
                    || (record.whole && !names.iter().any(|n| record.paths.contains(*n))))
        })
    };
    others.known_since <= range.base
        && others
            .turns
            .iter()
            .filter(|turn| turn.overlaps(span))
            .all(|turn| edited(*turn) || left_alone(*turn))
}

/// Whether `party` did anything in the folder during `span`.
fn worked(party: &Party, span: Span) -> bool {
    party.turns.iter().any(|turn| turn.overlaps(span))
        || party.records.iter().any(|r| r.span.overlaps(span))
        || party.edits.values().flatten().any(|e| e.overlaps(span))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(since: i64, until: i64) -> Span {
        Span { since, until }
    }

    fn turn(since: i64, until: i64, paths: &[&str]) -> Party {
        Party {
            turns: vec![span(since, until)],
            records: vec![Recorded {
                span: span(since, until),
                begun: since,
                seen: until,
                whole: true,
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            }],
            ..Party::default()
        }
    }

    fn unrecorded(since: i64, until: i64) -> Party {
        Party {
            turns: vec![span(since, until)],
            ..Party::default()
        }
    }

    fn edit(mut party: Party, path: &str, at: i64) -> Party {
        party
            .edits
            .entry(path.to_owned())
            .or_default()
            .push(span(at, at));
        party
    }

    fn evidence(own: Party, others: Party) -> Evidence {
        Evidence {
            own,
            others,
            alone_is_own: true,
        }
    }

    fn of(path: &str, evidence: &Evidence) -> Owner {
        owner(&[path], Range::from(100), evidence)
    }

    #[test]
    fn alone_in_the_folder_everything_is_the_threads() {
        let alone = evidence(turn(100, 200, &["a.rs"]), Party::default());
        assert_eq!(of("a.rs", &alone), Owner::Own);
        assert_eq!(of("by-hand.rs", &alone), Owner::Own);
        let before = evidence(turn(100, 200, &["a.rs"]), turn(10, 99, &["b.rs"]));
        assert_eq!(of("by-hand.rs", &before), Owner::Own, "the other had ended");
    }

    #[test]
    fn separate_turns_each_keep_what_they_changed() {
        let both = evidence(turn(100, 200, &["a.rs"]), turn(300, 400, &["b.rs"]));
        assert_eq!(of("a.rs", &both), Owner::Own);
        assert_eq!(of("b.rs", &both), Owner::Other);
    }

    #[test]
    fn an_edit_in_overlapping_turns_belongs_to_who_made_it() {
        let paths = ["a.rs", "b.rs"];
        let both = evidence(
            edit(turn(100, 300, &paths), "a.rs", 220),
            edit(turn(200, 400, &paths), "b.rs", 250),
        );
        assert_eq!(of("a.rs", &both), Owner::Own);
        assert_eq!(of("b.rs", &both), Owner::Other);
    }

    #[test]
    fn a_shell_change_in_overlapping_turns_is_uncertain() {
        let both = evidence(turn(100, 300, &["gen.rs"]), turn(200, 400, &["gen.rs"]));
        assert_eq!(of("gen.rs", &both), Owner::Uncertain);
        let running = evidence(turn(100, 300, &["gen.rs"]), unrecorded(200, i64::MAX));
        assert_eq!(of("gen.rs", &running), Owner::Uncertain);
    }

    #[test]
    fn a_change_outside_turns_is_uncertain_once_another_thread_worked() {
        let both = evidence(turn(100, 200, &["a.rs"]), turn(300, 400, &["b.rs"]));
        assert_eq!(of("by-hand.rs", &both), Owner::Uncertain);
    }

    #[test]
    fn a_workers_change_is_the_threads_own() {
        let mut own = turn(100, 200, &["a.rs"]);
        own.turns.push(span(250, 350));
        let both = evidence(
            edit(own, "worker.rs", 300),
            turn(300, 400, &["b.rs", "worker.rs"]),
        );
        assert_eq!(of("worker.rs", &both), Owner::Own);
    }

    #[test]
    fn a_file_both_threads_edited_is_own_in_both() {
        let mine = edit(turn(100, 300, &["a.rs"]), "a.rs", 150);
        let theirs = edit(turn(200, 400, &["a.rs"]), "a.rs", 250);
        assert_eq!(
            of("a.rs", &evidence(mine.clone(), theirs.clone())),
            Owner::Shared
        );
        assert_eq!(of("a.rs", &evidence(theirs, mine)), Owner::Shared);
    }

    #[test]
    fn a_turn_with_no_record_leaves_its_shell_changes_uncertain() {
        let both = evidence(unrecorded(100, 200), turn(300, 400, &["b.rs"]));
        assert_eq!(of("gen.rs", &both), Owner::Uncertain);
        let theirs = evidence(turn(100, 200, &["a.rs"]), unrecorded(300, 400));
        assert_eq!(of("gen.rs", &theirs), Owner::Uncertain);
    }

    #[test]
    fn what_was_not_read_whole_is_never_taken_for_certain() {
        let mut part = evidence(turn(100, 200, &["a.rs"]), Party::default());
        part.others.known_since = 150;
        assert_eq!(of("a.rs", &part), Owner::Uncertain);
        assert_eq!(of("by-hand.rs", &part), Owner::Uncertain);
        part.own = edit(Party::default(), "c.rs", 300);
        assert_eq!(
            of("c.rs", &part),
            Owner::OwnAtLeast,
            "its own edit was read, another's may not have been"
        );
        part.others.known_since = 100;
        assert_eq!(of("c.rs", &part), Owner::Own);

        let mut cut = evidence(unrecorded(300, 400), Party::default());
        cut.own.known_since = 150;
        assert_eq!(of("by-hand.rs", &cut), Owner::Own, "it was alone");
        cut.others = edit(Party::default(), "b.rs", 300);
        assert_eq!(of("b.rs", &cut), Owner::Uncertain, "own edits may be cut");
    }

    #[test]
    fn a_worktree_found_late_counts_only_what_is_proven() {
        let mut late = evidence(edit(unrecorded(100, 200), "a.rs", 150), Party::default());
        late.alone_is_own = false;
        assert_eq!(of("a.rs", &late), Owner::Own);
        assert_eq!(of("dirty-before.rs", &late), Owner::Uncertain);
    }

    #[test]
    fn only_evidence_inside_the_range_counts() {
        let own = edit(turn(100, 200, &["a.rs"]), "old.rs", 150);
        let both = evidence(own, turn(300, 400, &["b.rs"]));
        let late = Range::from(250);
        assert_eq!(owner(&["old.rs"], late, &both), Owner::Uncertain);
        assert_eq!(owner(&["a.rs"], late, &both), Owner::Uncertain);
        let ended = Range {
            until: 220,
            ..Range::from(100)
        };
        assert_eq!(owner(&["x.rs"], ended, &both), Owner::Own);
        assert_eq!(owner(&["b.rs"], ended, &both), Owner::Own);
    }

    #[test]
    fn a_range_reaches_back_to_the_start_of_its_turn() {
        let mut own = unrecorded(100, 200);
        own.records = turn(300, 400, &[]).records;
        let at = |since| Range::from(since).from_turn_start(&own).since;
        assert_eq!(at(301), 300);
        assert_eq!(at(250), 250);
        assert_eq!(Range::from(301).from_turn_start(&own).started, 300);
    }

    #[test]
    fn an_edit_is_the_threads_alone_only_while_the_others_turns_are_accounted_for() {
        let mine = || edit(turn(100, 200, &["a.rs"]), "a.rs", 150);
        let with = |others| of("a.rs", &evidence(mine(), others));
        assert_eq!(with(turn(300, 400, &["b.rs"])), Owner::Own);
        assert_eq!(with(unrecorded(300, 400)), Owner::OwnAtLeast);
        assert_eq!(with(unrecorded(300, i64::MAX)), Owner::OwnAtLeast);
        assert_eq!(with(unrecorded(120, 400)), Owner::Own, "edited during it");
        assert_eq!(with(unrecorded(10, 90)), Owner::Own, "before the diff");
        let named = turn(180, 400, &["a.rs"]);
        assert_eq!(with(named), Owner::OwnAtLeast, "after the edit");
        let mut part = turn(300, 400, &["b.rs"]);
        part.records[0].whole = false;
        assert_eq!(with(part), Owner::OwnAtLeast, "it had too many files");
        let mut late = turn(300, 400, &["b.rs"]);
        late.turns.push(span(410, 420));
        assert_eq!(with(late), Owner::OwnAtLeast, "its second turn is unknown");
    }

    #[test]
    fn a_renamed_file_is_known_by_either_name() {
        let own = edit(turn(100, 200, &[]), "old.rs", 150);
        let both = evidence(own, turn(100, 200, &[]));
        assert_eq!(
            owner(&["new.rs", "old.rs"], Range::from(100), &both),
            Owner::Own
        );
    }

    #[test]
    fn work_that_may_be_in_a_commit_is_never_certain() {
        let committed = Range {
            settled: 200,
            ..Range::from(100)
        };
        let of = |own: Party, others: Party| owner(&["a.rs"], committed, &evidence(own, others));
        let before = || edit(Party::default(), "a.rs", 150);
        let after = || edit(Party::default(), "a.rs", 250);
        assert_eq!(of(after(), before()), Owner::OwnAtLeast);
        assert_eq!(of(before(), after()), Owner::Uncertain);
        assert_eq!(of(Party::default(), before()), Owner::Uncertain);
        assert_eq!(of(before(), Party::default()), Owner::Own, "it is alone");
        assert_eq!(
            of(before(), unrecorded(300, 400)),
            Owner::Uncertain,
            "it is not"
        );
        let mut across = after();
        across.edits.insert("a.rs".into(), vec![span(150, 250)]);
        assert_eq!(of(across, unrecorded(300, 400)), Owner::Uncertain);
        let gone = edit(Party::default(), "a.rs", 90);
        assert_eq!(of(after(), gone), Owner::Own, "it was committed");
    }
}
