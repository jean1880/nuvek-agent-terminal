use super::*;

/// The text a part carries.
fn body(part: &str) -> &str {
    let text = part
        .strip_prefix("[part ")
        .and_then(|rest| rest.split_once("]\n"))
        .map_or(part, |(_, text)| text);
    text.strip_prefix("[… ")
        .and_then(|rest| rest.split_once("]\n"))
        .map_or(text, |(_, text)| text)
}

fn joined(parts: &[String]) -> String {
    parts.iter().map(|p| body(p)).collect()
}

#[test]
fn a_result_that_fits_one_message_is_that_message_unchanged() {
    assert_eq!(result_parts("", 64, 0).parts, vec![String::new()]);
    let one = result_parts("short answer", 64, 0);
    assert_eq!(one.parts, vec!["short answer".to_owned()]);
    assert_eq!(one.omitted, 0);
    let exact = "x".repeat(64);
    assert_eq!(result_parts(&exact, 64, 0).parts, vec![exact.clone()]);
    let over = "x".repeat(65);
    let two = result_parts(&over, 64, 0);
    assert_eq!(two.parts.len(), 2);
    assert!(two.parts[0].starts_with("[part 1/2]\n"));
    assert!(two.parts[1].starts_with("[part 2/2]\n"));
    assert_eq!(joined(&two.parts), over);
    assert_eq!(two.omitted, 0);
}

#[test]
fn a_long_result_is_split_in_order_every_part_within_the_cap() {
    let cap = 1024;
    let text: String = (0..3500)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    let split = result_parts(&text, cap, 0);
    let n = split.parts.len();
    assert!(n > 1 && n <= MAX_RESULT_PARTS, "{n} parts");
    for (i, part) in split.parts.iter().enumerate() {
        assert!(part.len() <= cap, "part {} is {} bytes", i + 1, part.len());
        assert!(part.starts_with(&format!("[part {}/{n}]\n", i + 1)));
    }
    assert_eq!(joined(&split.parts), text, "read back in full and in order");
    assert_eq!(split.omitted, 0);
    assert!(!split.parts[0].contains("were cut"));
}

#[test]
fn past_eight_parts_the_end_is_kept_and_the_first_says_how_much_was_cut() {
    let cap = 512;
    let text = format!("{}the final word", "y".repeat(cap * 12));
    let split = result_parts(&text, cap, 0);
    assert_eq!(split.parts.len(), MAX_RESULT_PARTS);
    for part in &split.parts {
        assert!(part.len() <= cap, "{} bytes", part.len());
    }
    let carried = joined(&split.parts);
    assert!(text.ends_with(&carried));
    assert_eq!(split.omitted, text.len() - carried.len());
    let first = &split.parts[0];
    assert!(
        first.starts_with(&format!("[part 1/8]\n{}", omission_note(split.omitted))),
        "the first part names the cut: {first}"
    );
    assert!(split.parts[MAX_RESULT_PARTS - 1].ends_with("the final word"));
    let earlier = result_parts("tail", cap, 300);
    assert_eq!(earlier.omitted, 300);
    assert_eq!(earlier.parts.len(), 1);
    assert!(earlier.parts[0].ends_with("tail"));
    assert!(earlier.parts[0].contains(&omission_note(300)));
}

#[test]
fn a_cut_never_splits_a_character() {
    for cap in 141..=148 {
        let text = "日本語🦀".repeat(100);
        let split = result_parts(&text, cap, 0);
        for part in &split.parts {
            assert!(part.len() <= cap, "cap {cap}: {} bytes", part.len());
        }
        let carried = joined(&split.parts);
        assert!(text.ends_with(&carried), "cap {cap}");
        assert_eq!(split.omitted, text.len() - carried.len(), "cap {cap}");
        assert!(split.omitted > 0, "cap {cap}: the cut is exercised");
        let whole = "日本語🦀".repeat(10);
        assert_eq!(
            joined(&result_parts(&whole, cap, 0).parts),
            whole,
            "cap {cap}"
        );
    }
}

#[test]
fn only_a_refused_auto_steer_goes_back_to_wait_for_the_next_turn() {
    use DeliveryState as D;
    for from in D::ALL {
        for policy in [Delivery::Auto, Delivery::NextTurn, Delivery::ThisRun] {
            let ok = matches!(from, D::Submitted | D::Unknown | D::DispatchReserved)
                && policy == Delivery::Auto;
            assert_eq!(
                requeue_refused_steer(from, policy).ok(),
                ok.then_some(D::QueuedNextTurn),
                "{from:?} {policy:?}"
            );
        }
        if from == D::Submitted {
            assert!(delivery_step(from, D::QueuedNextTurn).is_err());
        }
    }
}

#[test]
fn a_cap_too_small_for_a_header_and_note_still_bounds_every_part() {
    for cap in [1, 8, 12, 40] {
        let split = result_parts(&"z".repeat(400), cap, 0);
        assert!(!split.parts.is_empty());
        for part in &split.parts {
            assert!(part.len() <= cap, "cap {cap}: {} bytes", part.len());
        }
    }
}

/// Checks that the note's room is reserved for the most that can be cut.
#[test]
fn the_omission_note_survives_every_boundary_of_a_cap_that_fits_it() {
    for cap in 96..=160 {
        for len in (90..=1100).chain(9_990..=10_010) {
            for already_cut in [0, 1, 9, 99_999] {
                let split = result_parts(&"y".repeat(len), cap, already_cut);
                if split.omitted == 0 {
                    continue;
                }
                let first = split.parts.first().expect("a part");
                assert!(
                    first.contains(&omission_note(split.omitted)),
                    "cap {cap} len {len} cut {already_cut}: {first:?}"
                );
                assert!(split.parts.iter().all(|p| p.len() <= cap));
            }
        }
    }
}

#[test]
fn only_an_overdue_steer_is_confirmed_late() {
    use DeliveryState as D;
    for from in D::ALL {
        assert_eq!(
            confirm_late_steer(from).ok(),
            (from == D::Unknown).then_some(D::ProviderConfirmed),
            "{from:?}"
        );
    }
    assert!(delivery_step(D::Unknown, D::ProviderConfirmed).is_err());
}

#[test]
fn a_run_report_says_how_a_run_ended_unless_it_completed_with_words() {
    use crate::event::TurnState::{Completed, Failed, Interrupted};
    assert_eq!(run_report(Completed, "All done.", Some("x")), "All done.");
    assert!(run_report(Completed, " \n", None).contains("without a closing message"));
    let failed = run_report(Failed, "Half way.", Some("connection reset"));
    assert!(failed.starts_with("Half way.\n\n["), "{failed}");
    assert!(failed.ends_with("connection reset]"), "{failed}");
    assert_eq!(run_report(Failed, "", None), "[The run failed.]");
    assert!(run_report(Interrupted, "", Some("cancelled")).contains("interrupted"));
    let spent = run_report(Failed, "", Some("You have exhausted your quota"));
    assert!(spent.contains("usage limit"), "{spent}");
    let secret = format!("bad key {}_{}", "ghp", "Ab3D".repeat(9));
    assert!(!run_report(Failed, "", Some(&secret)).contains("Ab3DAb3D"));
}
