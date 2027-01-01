use tracing::debug;

/// Runs a built command with a timeout and captures its output.
pub fn run_command(
    cmd: std::process::Command,
    name: &str,
    timeout_secs: u64,
) -> Result<std::process::Output, String> {
    run(cmd, name, timeout_secs, false, None)
}

/// Runs a command with `input` written to its stdin.
pub fn run_command_with_input(
    cmd: std::process::Command,
    name: &str,
    timeout_secs: u64,
    input: Vec<u8>,
) -> Result<std::process::Output, String> {
    run(cmd, name, timeout_secs, false, Some(input))
}

/// Runs a command in its own process group, killing the whole group on timeout.
pub fn run_command_in_group(
    cmd: std::process::Command,
    name: &str,
    timeout_secs: u64,
) -> Result<std::process::Output, String> {
    run(cmd, name, timeout_secs, true, None)
}

/// Runs a command in its own process group, keeping at most `cap` bytes of each output.
pub fn run_command_in_group_capped(
    cmd: std::process::Command,
    name: &str,
    timeout_secs: u64,
    cap: usize,
) -> Result<std::process::Output, String> {
    run_capped(cmd, name, timeout_secs, true, cap, None).map(|(output, _)| output)
}

/// Runs a command keeping at most `cap` bytes of each output and counting dropped newlines.
pub fn run_command_capped(
    cmd: std::process::Command,
    name: &str,
    timeout_secs: u64,
    cap: usize,
) -> Result<(std::process::Output, usize), String> {
    run_capped(cmd, name, timeout_secs, false, cap, None)
}

/// Has a command told to end when the thread that starts it does, as when the app is killed.
pub(crate) fn die_with_app(cmd: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = libc::pid_t::try_from(std::process::id()).unwrap_or(0);
        let tie = move || {
            let signal = libc::SIGTERM as libc::c_ulong;
            if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if unsafe { libc::getppid() } != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        };
        unsafe { cmd.pre_exec(tie) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

fn run(
    cmd: std::process::Command,
    name: &str,
    timeout_secs: u64,
    group: bool,
    input: Option<Vec<u8>>,
) -> Result<std::process::Output, String> {
    run_capped(cmd, name, timeout_secs, group, usize::MAX, input).map(|(output, _)| output)
}

fn run_capped(
    mut cmd: std::process::Command,
    name: &str,
    timeout_secs: u64,
    group: bool,
    cap: usize,
    input: Option<Vec<u8>>,
) -> Result<(std::process::Output, usize), String> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    let command = name;
    cmd.stdin(if input.is_some() {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    })
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    if group {
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Could not run {command}: {err}"))?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }

    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_on_return = StopOnDrop(Arc::clone(&stop));
    type Drained = (Arc<Mutex<(Vec<u8>, usize)>>, mpsc::Receiver<()>);
    let drain = |pipe: Option<(Box<dyn Read + Send>, i32)>| -> Drained {
        let buffer = Arc::new(Mutex::new((Vec::new(), 0)));
        let (done, finished) = mpsc::channel();
        let sink = Arc::clone(&buffer);
        let stop = Arc::clone(&stop);
        #[cfg(test)]
        let probed = command == tests::PROBE_NAME;
        std::thread::spawn(move || {
            #[cfg(test)]
            let _live = tests::LiveDrain::enter(probed);
            if let Some((mut pipe, fd)) = pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if ready == 0 {
                        continue;
                    }
                    if ready < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if stop.load(Ordering::Relaxed) => break,
                        Ok(n) => {
                            if let Ok(mut kept) = sink.lock() {
                                let room = cap.saturating_sub(kept.0.len()).min(n);
                                kept.0.extend_from_slice(&chunk[..room]);
                                kept.1 += chunk[room..n].iter().filter(|b| **b == b'\n').count();
                            }
                        }
                    }
                }
            }
            let _ = done.send(());
        });
        (buffer, finished)
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| (p.as_raw_fd(), Box::new(p) as Box<dyn Read + Send>))
            .map(|(fd, p)| (p, fd)),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| (p.as_raw_fd(), Box::new(p) as Box<dyn Read + Send>))
            .map(|(fd, p)| (p, fd)),
    );

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                if group {
                    if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
                        unsafe { libc::killpg(pgid, libc::SIGKILL) };
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{command} did not finish within {timeout_secs}s"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(err) => return Err(format!("Failed while waiting for {command}: {err}")),
        }
    };

    const EXIT_GRACE: Duration = Duration::from_millis(500);
    let grace_end = Instant::now() + EXIT_GRACE;
    let collect = |(buffer, finished): Drained| -> (Vec<u8>, usize) {
        let wait = grace_end.saturating_duration_since(Instant::now());
        if finished.recv_timeout(wait).is_err() {
            debug!("{command} exited but left its output open; taking what arrived");
        }
        buffer.lock().map(|kept| kept.clone()).unwrap_or_default()
    };
    let (stdout, dropped) = collect(stdout);
    let (stderr, _) = collect(stderr);
    let output = std::process::Output {
        status,
        stdout,
        stderr,
    };
    Ok((output, dropped))
}

/// How a command run by [`run_command_tailed`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailedEnd {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

/// A finished command with the last bytes of its output and errors, in the order written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tailed {
    pub end: TailedEnd,
    pub tail: Vec<u8>,
    pub cut: bool,
}

/// Runs a command in its own process group until it ends, `cancel` is set or time is up.
pub fn run_command_tailed(
    mut cmd: std::process::Command,
    name: &str,
    timeout: std::time::Duration,
    cap: usize,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Tailed, String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    const EXIT_GRACE: Duration = Duration::from_millis(500);
    let failed = |err: std::io::Error| format!("Could not run {name}: {err}");
    let (mut reader, writer) = std::io::pipe().map_err(failed)?;
    cmd.stdin(std::process::Stdio::null())
        .stdout(writer.try_clone().map_err(failed)?)
        .stderr(writer)
        .process_group(0);
    let mut child = cmd.spawn().map_err(failed)?;
    drop(cmd);

    let started = Instant::now();
    let mut tail = std::collections::VecDeque::new();
    let mut cut = false;
    let mut open = true;
    let mut end: Option<(TailedEnd, Instant)> = None;
    let mut chunk = [0u8; 8192];
    loop {
        if let Some((end, at)) = end {
            if !open || at.elapsed() >= EXIT_GRACE {
                return Ok(Tailed {
                    end,
                    tail: tail.into(),
                    cut,
                });
            }
        } else {
            let stop = if cancel.load(Ordering::Relaxed) {
                Some(TailedEnd::Cancelled)
            } else if started.elapsed() >= timeout {
                Some(TailedEnd::TimedOut)
            } else {
                None
            };
            if stop.is_some() {
                if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
                    unsafe { libc::killpg(pgid, libc::SIGKILL) };
                }
                let _ = child.kill();
                let _ = child.wait();
                end = stop.map(|stop| (stop, Instant::now()));
            } else if let Some(status) = child
                .try_wait()
                .map_err(|err| format!("Failed while waiting for {name}: {err}"))?
            {
                end = Some((TailedEnd::Exited(status), Instant::now()));
            }
        }
        if !open {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let mut pfd = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 50) } <= 0 {
            continue;
        }
        match reader.read(&mut chunk) {
            Ok(0) => open = false,
            Ok(n) => {
                tail.extend(&chunk[..n]);
                if tail.len() > cap {
                    tail.drain(..tail.len() - cap);
                    cut = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => open = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    pub(super) const PROBE_NAME: &str = "exec-drain-probe";
    static LIVE_DRAINS: AtomicUsize = AtomicUsize::new(0);

    /// Counts one probed drain thread while it lives.
    pub(super) struct LiveDrain(bool);
    impl LiveDrain {
        pub(super) fn enter(probed: bool) -> Self {
            if probed {
                LIVE_DRAINS.fetch_add(1, Ordering::SeqCst);
            }
            Self(probed)
        }
    }
    impl Drop for LiveDrain {
        fn drop(&mut self) {
            if self.0 {
                LIVE_DRAINS.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    /// Checks that a capped run keeps only the first bytes.
    #[test]
    fn a_capped_run_keeps_only_the_first_bytes() {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(
            "i=0; while [ $i -lt 2000 ]; do printf 'abcdefghij'; i=$((i+1)); done; echo done >&2",
        );
        let out = run_command_in_group_capped(cmd, "capped", 10, 1000).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 1000);
        assert!(out.stdout.starts_with(b"abcdefghij"));
        assert_eq!(out.stderr, b"done\n");
    }

    fn tailed(script: &str, timeout: Duration, cancel: bool) -> Tailed {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        let cancel = std::sync::atomic::AtomicBool::new(cancel);
        run_command_tailed(cmd, "tailed", timeout, 1000, &cancel).unwrap()
    }

    #[test]
    fn a_tailed_run_keeps_the_last_bytes_of_both_outputs_in_order() {
        let long = Duration::from_secs(20);
        let out = tailed(
            "i=0; while [ $i -lt 2000 ]; do echo abcdefghi; i=$((i+1)); done; echo out; echo err >&2; exit 3",
            long,
            false,
        );
        assert!(matches!(out.end, TailedEnd::Exited(s) if s.code() == Some(3)));
        assert_eq!(out.tail.len(), 1000);
        assert!(out.cut);
        assert!(out.tail.ends_with(b"abcdefghi\nout\nerr\n"));
        let short = tailed("echo one; echo two >&2", long, false);
        assert_eq!(
            (short.tail.as_slice(), short.cut),
            (&b"one\ntwo\n"[..], false)
        );
    }

    #[test]
    fn a_tailed_run_ends_on_time_or_when_cancelled_even_while_it_floods() {
        let flood = "while :; do echo flood; done";
        let out = tailed(flood, Duration::from_millis(200), false);
        assert_eq!(out.end, TailedEnd::TimedOut);
        assert!(out.cut);
        let out = tailed(flood, Duration::from_secs(20), true);
        assert_eq!(out.end, TailedEnd::Cancelled);
        let held = tailed("sleep 30 & echo gone", Duration::from_secs(20), false);
        assert!(matches!(held.end, TailedEnd::Exited(s) if s.success()));
        assert_eq!(held.tail, b"gone\n");
    }

    /// Kills the holder process when dropped.
    struct Holder(i32);
    impl Drop for Holder {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    /// Checks that a silent background holder does not keep the drains alive.
    #[test]
    fn a_silent_background_holder_does_not_keep_the_drains_alive() {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg("sleep 30 & echo $!");
        let out = run_command(cmd, PROBE_NAME, 10).unwrap();
        let pid: i32 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("the shell prints the holder's pid");
        let _holder = Holder(pid);
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the holder is alive");

        let deadline = Instant::now() + Duration::from_secs(2);
        while LIVE_DRAINS.load(Ordering::SeqCst) != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            LIVE_DRAINS.load(Ordering::SeqCst),
            0,
            "a drain thread is still blocked on the silent holder's pipe"
        );
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "the holder outlived the drains"
        );
    }
}
