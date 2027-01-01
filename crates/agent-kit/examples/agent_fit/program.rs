use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use agent_kit::exec::run_command_in_group_capped;
use serde_json::Value;

use crate::report::{readable, Trouble};

const NOWHERE: &str = "http://127.0.0.1:9";
const COMMAND_SECS: u64 = 60;
const OUTPUT_CAP: usize = 64 * 1024;
const STDERR_LINES: usize = 200;
const EXIT_WAIT: Duration = Duration::from_secs(3);
const EXIT_POLL: Duration = Duration::from_millis(20);

/// An agent program and the empty home it runs in.
pub struct Program {
    path: PathBuf,
    home: PathBuf,
    answer_wait: Duration,
}

/// One line a running program wrote.
enum Line {
    Out(String),
    Err(String),
}

/// A started program whose output is being read.
pub struct Running {
    child: Child,
    group: Option<libc::pid_t>,
    stdin: Option<ChildStdin>,
    lines: Receiver<Line>,
    errors: Vec<String>,
    answer_wait: Duration,
}

/// What came of waiting for a frame.
#[derive(Debug, PartialEq)]
pub enum Next {
    Frame(Value),
    Ended,
    Silent,
}

impl Program {
    /// Prepares `home` for a program that must find no settings and no account.
    pub fn new(path: &Path, home: &Path, answer_wait: Duration) -> std::io::Result<Self> {
        for folder in ["work", "codex", "tmp"] {
            std::fs::create_dir_all(home.join(folder))?;
        }
        Ok(Self {
            path: path.to_owned(),
            home: home.to_owned(),
            answer_wait,
        })
    }

    /// Returns the program's path as an adapter takes it.
    pub fn name(&self) -> String {
        self.path.display().to_string()
    }

    /// Returns a path in the program's home.
    pub fn file(&self, name: &str) -> PathBuf {
        self.home.join(name)
    }

    /// Returns the folder the program works in.
    pub fn folder(&self) -> String {
        self.file("work").display().to_string()
    }

    fn command(&self, args: &[String]) -> Command {
        let mut command = Command::new(&self.path);
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("LANG", "C.UTF-8")
            .env("HOME", &self.home)
            .env("TMPDIR", self.file("tmp"))
            .env("CODEX_HOME", self.file("codex"))
            .env("ANTHROPIC_BASE_URL", NOWHERE)
            .env("OPENAI_BASE_URL", NOWHERE)
            .env("DISABLE_AUTOUPDATER", "1")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .current_dir(self.file("work"));
        command
    }

    /// Runs the program to its end and returns its output, or what went wrong.
    pub fn run(&self, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let output = run_command_in_group_capped(
            self.command(&args),
            "the program",
            COMMAND_SECS,
            OUTPUT_CAP,
        )?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(readable(&String::from_utf8_lossy(&output.stderr)))
        }
    }

    /// Starts the program with pipes to talk to it.
    pub fn start(&self, args: &[String]) -> Result<Running, Trouble> {
        let failed = |why: String| Trouble::Unchecked(format!("the program did not start: {why}"));
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| failed(e.to_string()))?;
        let (to, lines) = channel();
        if let Some(out) = child.stdout.take() {
            read_lines(out, to.clone(), Line::Out);
        }
        if let Some(err) = child.stderr.take() {
            read_lines(err, to, Line::Err);
        }
        Ok(Running {
            group: libc::pid_t::try_from(child.id()).ok(),
            stdin: child.stdin.take(),
            child,
            lines,
            errors: Vec::new(),
            answer_wait: self.answer_wait,
        })
    }
}

/// Sends each line of `from` to `to` until either end closes.
fn read_lines(from: impl Read + Send + 'static, to: Sender<Line>, wrap: fn(String) -> Line) {
    std::thread::spawn(move || {
        for line in BufReader::new(from).split(b'\n') {
            let Ok(line) = line else { return };
            let text = String::from_utf8_lossy(&line).into_owned();
            if to.send(wrap(text)).is_err() {
                return;
            }
        }
    });
}

impl Running {
    /// Writes one line to the program; an ended program shows at the next read.
    pub fn send(&mut self, line: &str) {
        if let Some(stdin) = &mut self.stdin {
            if writeln!(stdin, "{line}").is_err() {
                self.stdin = None;
            }
        }
    }

    /// Returns when a question asked now has waited long enough.
    pub fn deadline(&self) -> Instant {
        Instant::now() + self.answer_wait
    }

    /// Waits for the next JSON frame.
    pub fn next(&mut self, deadline: Instant) -> Next {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Next::Silent;
            }
            match self.lines.recv_timeout(left) {
                Ok(Line::Out(line)) => {
                    if let Ok(frame) = serde_json::from_str(&line) {
                        return Next::Frame(frame);
                    }
                }
                Ok(Line::Err(line)) => self.keep_error(line),
                Err(RecvTimeoutError::Timeout) => return Next::Silent,
                Err(RecvTimeoutError::Disconnected) => return Next::Ended,
            }
        }
    }

    fn keep_error(&mut self, line: String) {
        if self.errors.len() < STDERR_LINES && !line.trim().is_empty() {
            self.errors.push(line);
        }
    }

    /// Ends the program and returns what it wrote to stderr.
    pub fn stop(mut self) -> Vec<String> {
        self.end();
        while let Ok(line) = self.lines.recv_timeout(EXIT_POLL) {
            if let Line::Err(line) = line {
                self.keep_error(line);
            }
        }
        std::mem::take(&mut self.errors)
    }

    /// Closes the program's input, gives it a moment to end, then kills its group and reaps it.
    fn end(&mut self) {
        self.stdin = None;
        let deadline = Instant::now() + EXIT_WAIT;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(EXIT_POLL);
        }
        if let Some(group) = self.group.take() {
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.end();
    }
}
