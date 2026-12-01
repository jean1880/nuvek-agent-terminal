//! A saved prompt's body and its placeholders: any text, never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &str| {
    let _ = agent_core::saved_prompts::parse(body);
});
