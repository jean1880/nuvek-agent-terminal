use std::process::Stdio;
use std::time::Duration;

use agent_core::line_split::{Line, LineSplitter, MAX_AGENT_LINE_BYTES};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::time::timeout;

const READ_CHUNK: usize = 64 * 1024;
const WAITING_LINES: usize = 256;
const TERM_GRACE: Duration = Duration::from_secs(3);
const EXIT_GRACE: Duration = Duration::from_secs(5);
const WRITE_LIMIT: Duration = Duration::from_secs(30);

/// One thing a running agent printed.
#[derive(Debug, PartialEq, Eq)]
pub enum Printed {
    Line(String),
    ErrorLine(String),
    TooLong,
}

/// A running agent process.
pub struct AgentProcess {
    child: Child,
    stdin: ChildStdin,
    printed: mpsc::Receiver<Printed>,
}

impl AgentProcess {
    /// Starts `argv` in `folder`, in a process group of its own that ends with the calling thread.
    pub fn start(argv: &[String], folder: &str) -> Result<Self, String> {
        let (program, args) = argv.split_first().ok_or("the command line is empty")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(folder)
            .env("CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(target_os = "linux")]
        end_with_this_thread(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("could not start {program}: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(format!("{program} started without its pipes"));
        };
        let (tell, printed) = mpsc::channel(WAITING_LINES);
        tokio::spawn(read(stdout, tell.clone(), Printed::Line));
        tokio::spawn(read(stderr, tell, Printed::ErrorLine));
        Ok(Self {
            child,
            stdin,
            printed,
        })
    }

    /// Returns the next thing printed, or nothing once both outputs have closed.
    pub async fn next(&mut self) -> Option<Printed> {
        self.printed.recv().await
    }

    /// Writes lines to the agent.
    pub async fn write(&mut self, lines: &[String]) -> Result<(), String> {
        for line in lines {
            let bytes = format!("{line}\n").into_bytes();
            timeout(WRITE_LIMIT, self.stdin.write_all(&bytes))
                .await
                .map_err(|_| "the agent stopped reading its input".to_owned())?
                .map_err(|e| format!("the agent's input closed: {e}"))?;
        }
        Ok(())
    }

    /// Waits for a process whose outputs have closed, ending it if it lingers.
    pub async fn wait(mut self) -> Option<i32> {
        match timeout(EXIT_GRACE, self.child.wait()).await {
            Ok(ended) => ended.ok().and_then(|s| s.code()),
            Err(_) => self.stop().await,
        }
    }

    /// Asks the whole group to end, then kills what is left of it.
    pub async fn stop(mut self) -> Option<i32> {
        let group = self.child.id();
        signal(group, Ending::Ask);
        self.printed.close();
        let ended = timeout(TERM_GRACE, self.child.wait()).await;
        signal(group, Ending::Kill);
        match ended {
            Ok(status) => status.ok().and_then(|s| s.code()),
            Err(_) => {
                let _ = self.child.kill().await;
                None
            }
        }
    }
}

/// How firmly a process group is ended.
#[derive(Clone, Copy)]
enum Ending {
    Ask,
    Kill,
}

/// Signals every process of a group.
#[cfg(unix)]
fn signal(group: Option<u32>, ending: Ending) {
    let signal = match ending {
        Ending::Ask => libc::SIGTERM,
        Ending::Kill => libc::SIGKILL,
    };
    if let Some(group) = group.and_then(|g| i32::try_from(g).ok()).filter(|g| *g > 1) {
        unsafe {
            libc::kill(-group, signal);
        }
    }
}

/// Leaves ending the process to its handle where there are no process groups.
#[cfg(not(unix))]
fn signal(_group: Option<u32>, _ending: Ending) {}

/// Makes the kernel end the process when the thread that started it ends.
#[cfg(target_os = "linux")]
fn end_with_this_thread(command: &mut Command) {
    let parent = std::process::id();
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if u32::try_from(libc::getppid()) != Ok(parent) {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// Reads one output to its end, line by line.
async fn read(
    mut from: impl AsyncRead + Unpin,
    tell: mpsc::Sender<Printed>,
    line: fn(String) -> Printed,
) {
    let text = |bytes: Vec<u8>| line(String::from_utf8_lossy(&bytes).into_owned());
    let mut splitter = LineSplitter::new(MAX_AGENT_LINE_BYTES);
    let mut buffer = vec![0; READ_CHUNK];
    while let Ok(count @ 1..) = from.read(&mut buffer).await {
        let mut chunk = &buffer[..count];
        while let Some(found) = splitter.next_line(&mut chunk) {
            let printed = match found {
                Line::Text(bytes) => text(bytes),
                Line::TooLong => Printed::TooLong,
            };
            if tell.send(printed).await.is_err() {
                return;
            }
        }
    }
    if let Some(bytes) = splitter.finish() {
        let _ = tell.send(text(bytes)).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Vec<String> {
        ["/bin/sh", "-c", script].map(str::to_owned).to_vec()
    }

    #[tokio::test]
    async fn lines_go_in_and_come_out() {
        let mut agent =
            AgentProcess::start(&shell("read a; echo \"got $a\"; exit 3"), "/").expect("started");
        agent.write(&["hello".to_owned()]).await.expect("written");
        assert_eq!(agent.next().await, Some(Printed::Line("got hello".into())));
        assert_eq!(agent.next().await, None);
        assert_eq!(agent.wait().await, Some(3));
    }

    #[tokio::test]
    async fn stopping_ends_the_agents_own_children_too() {
        let script = "sleep 300 & echo $!; trap '' TERM; wait";
        let mut agent = AgentProcess::start(&shell(script), "/").expect("started");
        let Some(Printed::Line(pid)) = agent.next().await else {
            panic!("no pid");
        };
        let pid: i32 = pid.parse().expect("a pid");
        agent.stop().await;
        for _ in 0..100 {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the child {pid} is still running");
    }
}
