//! A thread's tags: whatever is typed, an accepted tag is one short word redaction leaves alone.
#![no_main]

use agent_core::redact::redact;
use agent_core::thread_tag::{normalize_tag, parse_tags, MAX_TAG_CHARS};
use libfuzzer_sys::fuzz_target;

fn check(tag: &str) {
    assert!(!tag.is_empty());
    assert!(tag.chars().count() <= MAX_TAG_CHARS);
    assert!(!tag
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == ','));
    assert_eq!(redact(tag), tag);
}

fuzz_target!(|input: &str| {
    if let Ok(tag) = normalize_tag(input) {
        check(&tag);
    }
    if let Ok(tags) = parse_tags(input) {
        tags.iter().for_each(|tag| check(tag));
    }
});
