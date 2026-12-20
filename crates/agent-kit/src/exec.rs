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
