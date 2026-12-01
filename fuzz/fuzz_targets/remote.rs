//! What another machine sends back, and a stored thread folder: read, never a panic.
#![no_main]

use agent_core::remote::{parse_probe, ThreadFolder};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: (&str, &str)| {
    let (cli, stdout) = input;
    let _ = parse_probe(cli, stdout);
    let _ = ThreadFolder::parse(stdout);
});
