//! An approval the app answers itself is answered before its card is emitted: nothing about it
//! reaches the view, the sidebar, a notification or the screen reader. One whose answer cannot be
//! sent is shown, so the user can still answer it.

use super::*;

/// Answers a first `command` card "Allow for session", so the session has a rule for it.
fn allow_for_session(session: &ChatSession, seen: &Seen, command: &str) {
    feed(session, &can_use_tool("r0", command));
    assert!(offered(seen, "r0").contains(&Decision::AllowForSession));
    session.respond_approval("r0", Decision::AllowForSession);
    assert_eq!(resolution(seen, "r0"), Some(Decision::AllowForSession));
    assert_eq!(session.inner.session_rules.borrow().rules.len(), 1);
}

/// Whatever was emitted about `id`.
fn about(seen: &Seen, id: &str) -> Vec<Envelope> {
    seen.borrow()
        .iter()
        .filter(|e| e.request.as_deref() == Some(id))
        .cloned()
        .collect()
}

#[test]
fn an_automatic_allow_is_answered_before_anything_is_shown() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) = recording(
            ctx,
            tmp.path(),
            Box::new(agent_core::claude::ClaudeAdapter::new()),
        );
        allow_for_session(&session, &seen, "touch b.tmp");
        feed(&session, &can_use_tool("r1", "touch b.tmp"));
        assert!(pump_until(ctx, 10, || stdin_log(tmp.path()).contains("\"r1\"")));
        assert!(about(&seen, "r1").is_empty(), "{:?}", about(&seen, "r1"));
        assert!(allowed_unseen(&session, &seen, "r1"));
        assert!(session.inner.unseen.borrow().is_empty());
        assert!(session.inner.pending_rules.borrow().is_empty());
        // A call no rule covers still asks.
        feed(&session, &can_use_tool("r2", "mkdir dd"));
        assert!(offered(&seen, "r2").contains(&Decision::Allow));
        assert_eq!(resolution(&seen, "r2"), None);
        session.shutdown(false);
    });
}

#[test]
fn an_automatic_answer_that_cannot_be_sent_shows_the_card() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) = recording(
            ctx,
            tmp.path(),
            Box::new(agent_core::claude::ClaudeAdapter::new()),
        );
        allow_for_session(&session, &seen, "touch b.tmp");
        // While a chosen answer is being saved, the session sends nothing.
        session.inner.answer_adopting.set(true);
        feed(&session, &can_use_tool("r1", "touch b.tmp"));
        session.inner.answer_adopting.set(false);
        assert!(offered(&seen, "r1").contains(&Decision::Allow));
        assert_eq!(resolution(&seen, "r1"), None, "left for the user to answer");
        assert!(session.inner.unseen.borrow().is_empty());
        session.respond_approval("r1", Decision::Allow);
        assert_eq!(resolution(&seen, "r1"), Some(Decision::Allow));
        assert!(pump_until(ctx, 10, || stdin_log(tmp.path()).contains("\"r1\"")));
        session.shutdown(false);
    });
}

#[test]
fn only_an_allow_alone_is_held_back() {
    let resolved = |decision| Envelope::new(Event::ApprovalResolved { decision }).request("r");
    assert!(answered_allow(&[resolved(Decision::Allow)]));
    assert!(answered_allow(&[resolved(Decision::AllowForSession)]));
    assert!(!answered_allow(&[]), "nothing was sent");
    assert!(!answered_allow(&[resolved(Decision::Deny)]));
    assert!(!answered_allow(&[
        Envelope::new(Event::ApprovalExpired).request("r")
    ]));
    assert!(!answered_allow(&[
        resolved(Decision::Allow),
        Envelope::new(Event::ApprovalExpired).request("r")
    ]));
}
