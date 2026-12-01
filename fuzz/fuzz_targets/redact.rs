//! Secret redaction runs on every persisted event and every hand-off: any text, never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let _ = agent_core::redact::redact(text);
});
