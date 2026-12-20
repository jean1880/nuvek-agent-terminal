#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &str| {
    let _ = agent_core::search_query::SearchQuery::parse(input);
    let _ = agent_core::search_query::compile(input);
});
