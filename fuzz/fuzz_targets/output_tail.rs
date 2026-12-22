#![no_main]

use agent_core::terminal_excerpt::OutputTail;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: (u8, u8, &str)| {
    const MARKER: &str = "-----BEGIN ";
    let (keep, step, data) = input;
    let keep = usize::from(keep);
    let mut tail = OutputTail::new(keep);
    for chunk in data.as_bytes().chunks(usize::from(step).max(1)) {
        tail.push(chunk);
    }
    let (kept, earlier) = tail.finish();
    assert!(kept.len() <= keep * 2 + MARKER.len());
    let rest = if data.ends_with(&kept) {
        kept.as_str()
    } else {
        kept.strip_prefix(MARKER).expect("only a marker is added")
    };
    let dropped = data.strip_suffix(rest).expect("the end of the output");
    assert!(rest.is_empty() || dropped.is_empty() || dropped.ends_with(['\n', '\r']));
    assert_eq!(earlier.chars, dropped.chars().count());
    assert_eq!(earlier.lines, dropped.matches('\n').count());
});
