mod answers;
mod claude;
mod codex;
mod program;
mod protocol;
mod report;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use agent_core::claude::parse_version;
use agent_core::delegation::launch::DelegationBinding;
use agent_core::delegation::token::{CapabilityToken, InstanceNonce};

use program::Program;
use report::{readable, Report, Trouble, Verdict};

const USAGE: &str = "usage: agent_fit claude|codex <program> <expected version>";
const ANSWER_WAIT: Duration = Duration::from_secs(40);

/// Which agent's adapter a program is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
}

/// Returns a delegation binding that reaches nothing.
pub fn idle_binding() -> DelegationBinding {
    DelegationBinding {
        command: "/bin/true".to_owned(),
        endpoint: "/nonexistent/agent-terminal.sock".to_owned(),
        instance: InstanceNonce::from_bytes([1; 16]),
        token: CapabilityToken::from_random([1; 32]),
    }
}

/// Checks one installed program against the app's adapter for it.
pub fn check(agent: Agent, program: &Program, expected: &str, as_root: bool) -> Report {
    let mut report = Report::default();
    let reported = match program.run(&["--version"]) {
        Ok(text) => text,
        Err(why) => {
            report.trouble(Trouble::Unchecked(format!("--version failed: {why}")));
            return report;
        }
    };
    let Some(version) = parse_version(&reported) else {
        report.mismatch(format!(
            "--version prints no version the app can read: {}",
            readable(&reported)
        ));
        return report;
    };
    if Some(version) != parse_version(expected) {
        report.trouble(Trouble::Unchecked(format!(
            "the program says it is {}, not {expected}",
            readable(&reported)
        )));
        return report;
    }
    report.pass(format!("--version reports {expected}"));
    match agent {
        Agent::Claude => claude::check(program, expected, as_root, &mut report),
        Agent::Codex => codex::check(program, &mut report),
    }
    report
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [agent, path, expected] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(Verdict::Unchecked.exit_code());
    };
    let (agent, name) = match agent.as_str() {
        "claude" => (Agent::Claude, "Claude Code"),
        "codex" => (Agent::Codex, "Codex"),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(Verdict::Unchecked.exit_code());
        }
    };
    let home = match tempfile::Builder::new().prefix("agent-fit-").tempdir() {
        Ok(home) => home,
        Err(e) => {
            eprintln!("no temporary home: {e}");
            return ExitCode::from(Verdict::Unchecked.exit_code());
        }
    };
    let program = match Program::new(Path::new(path), home.path(), ANSWER_WAIT) {
        Ok(program) => program,
        Err(e) => {
            eprintln!("no temporary home: {e}");
            return ExitCode::from(Verdict::Unchecked.exit_code());
        }
    };
    let report = check(agent, &program, expected, claude::is_root());
    for line in report.lines(&format!("{name} {expected}")) {
        println!("{line}");
    }
    ExitCode::from(report.verdict().exit_code())
}
