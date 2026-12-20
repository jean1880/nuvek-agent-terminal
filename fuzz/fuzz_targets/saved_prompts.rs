#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &str| {
    let _ = agent_core::saved_prompts::parse(body);
});
