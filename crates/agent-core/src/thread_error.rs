//! Whether a thread's work ended on an error, read from its events, so the sidebar can pull the
//! thread up and mark it until the user deals with it.
//!
//! Two things count: the last turn that ran to an end failed (an interrupted turn was stopped on
//! purpose and changes nothing), or the agent process exited unexpectedly and none has started
//! since. A later completed turn clears both; a process that starts again clears only the exit,
//! so a turn a crash cut short stays marked after the restart. The store reads the same rule in
//! SQL (`ThreadSummary::error`); [`ErrorMark::observe`] keeps it live for an open thread.

use crate::event::{Event, TurnState};

/// Most characters of the reason a tooltip or screen reader is given.
const MAX_REASON: usize = 160;

/// Why a thread's work ended on an error, as far as its events say; the default is none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorMark {
    /// The last turn to end failed: its error text, empty when it gave none.
    pub turn: Option<String>,
    /// The agent process exited unexpectedly and no process has started since: its exit code,
    /// `None` inside when it was killed by a signal.
    pub exit: Option<Option<i32>>,
}

impl ErrorMark {
    /// Whether the thread is marked.
    pub fn is_set(&self) -> bool {
        self.turn.is_some() || self.exit.is_some()
    }

    /// Takes one live event into account.
    pub fn observe(&mut self, event: &Event) {
        match event {
            Event::TurnCompleted {
                state: TurnState::Failed,
                error,
                ..
            } => self.turn = Some(error.clone().unwrap_or_default()),
            Event::TurnCompleted {
                state: TurnState::Completed,
                ..
            } => *self = Self::default(),
            Event::SessionExited {
                expected: false,
                code,
            } => self.exit = Some(*code),
            Event::SessionStarted { .. } => self.exit = None,
            _ => {}
        }
    }

    /// What went wrong, as one plain, redacted line for a tooltip or a screen reader; `None`
    /// when the thread is not marked.
    pub fn reason(&self) -> Option<String> {
        let text = match (&self.turn, &self.exit) {
            (Some(error), _) if !error.trim().is_empty() => format!("Turn failed: {error}"),
            (Some(_), _) => "Turn failed".to_owned(),
            (None, Some(Some(code))) => format!("The agent exited unexpectedly (code {code})"),
            (None, Some(None)) => "The agent exited unexpectedly".to_owned(),
            (None, None) => return None,
        };
        Some(crate::a11y_announce::plain(&text, MAX_REASON))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(state: TurnState, error: Option<&str>) -> Event {
        Event::TurnCompleted {
            state,
            usage: None,
            cost_usd: None,
            error: error.map(str::to_owned),
            model: None,
            billing: None,
        }
    }

    fn exited(expected: bool, code: Option<i32>) -> Event {
        Event::SessionExited { code, expected }
    }

    fn started() -> Event {
        Event::SessionStarted {
            native_id: "s".into(),
            model: None,
            cwd: None,
        }
    }

    fn after(events: &[Event]) -> ErrorMark {
        let mut mark = ErrorMark::default();
        events.iter().for_each(|e| mark.observe(e));
        mark
    }

    #[test]
    fn a_failed_turn_marks_until_a_turn_completes() {
        let failed = after(&[turn(TurnState::Failed, Some("Can't reach the API server"))]);
        assert!(failed.is_set());
        assert_eq!(
            failed.reason().as_deref(),
            Some("Turn failed: Can't reach the API server")
        );
        // Stopping on purpose is not news: the failure stands.
        let stopped = after(&[
            turn(TurnState::Failed, None),
            turn(TurnState::Interrupted, None),
        ]);
        assert_eq!(stopped.reason().as_deref(), Some("Turn failed"));
        assert!(!after(&[
            turn(TurnState::Failed, None),
            turn(TurnState::Completed, None)
        ])
        .is_set());
        assert!(!after(&[turn(TurnState::Interrupted, None)]).is_set());
    }

    #[test]
    fn an_unexpected_exit_marks_until_a_process_starts_but_a_failed_turn_stays() {
        let dead = after(&[exited(false, Some(3))]);
        assert_eq!(
            dead.reason().as_deref(),
            Some("The agent exited unexpectedly (code 3)")
        );
        assert!(!after(&[exited(false, None), started()]).is_set());
        assert!(!after(&[exited(true, Some(1))]).is_set(), "asked for");
        // A crash mid-turn: the adapter fails the turn, the restart does not clear it.
        let crashed = after(&[
            turn(TurnState::Failed, Some("the agent exited mid-turn")),
            exited(false, Some(1)),
            started(),
        ]);
        assert_eq!(
            crashed.reason().as_deref(),
            Some("Turn failed: the agent exited mid-turn")
        );
        assert!(!after(&[exited(false, Some(1)), turn(TurnState::Completed, None)]).is_set());
    }

    #[test]
    fn the_reason_is_redacted_and_one_short_line() {
        let key = format!("sk-ant-api03-{}", "a".repeat(40));
        let mark = after(&[turn(
            TurnState::Failed,
            Some(&format!("bad key {key}\n\n{}", "x".repeat(400))),
        )]);
        let reason = mark.reason().expect("marked");
        assert!(!reason.contains(&key), "{reason}");
        assert!(!reason.contains('\n'));
        assert!(reason.chars().count() <= MAX_REASON);
        assert_eq!(ErrorMark::default().reason(), None);
    }
}
