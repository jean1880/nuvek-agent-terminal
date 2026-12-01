//! Agent-written shell command lines read for the approval card: any text, never a panic.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|command: &str| {
    let _ = agent_core::git_command::split(command);
    let _ = agent_core::git_command::describe_command(command);
    let _ = agent_core::agent_command::parse(command);
});
