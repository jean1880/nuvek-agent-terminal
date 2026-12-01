//! Stored envelopes folded into the activity graph and its summaries: any lines, any order,
//! never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let _ = agent_core::activity::fold_lines(text);
});
