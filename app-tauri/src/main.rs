#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

use agent_terminal_app::{run, startup};

fn main() -> ExitCode {
    let source = match startup::source(std::env::args().skip(1), std::env::current_dir().ok()) {
        Ok(source) => source,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::from(2);
        }
    };
    match run(source) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("the window could not be opened: {why}");
            ExitCode::FAILURE
        }
    }
}
