use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::git_settings::{Proof, Unproved};

pub(super) const TIME_CAP: Duration = Duration::from_secs(1);
const SLOW_FOR: Duration = Duration::from_secs(10);
const OUTPUT_CAP: usize = 64 << 20;

pub(super) const HARMLESS: &[(&str, &str)] =
    &[("core.fsmonitor", "false"), ("core.hookspath", "/dev/null")];

const PASSED_ON: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

const NO_ANSWER: Unproved = Unproved("git gave no answer");
pub(super) const SLOW_REPOSITORY: Unproved = Unproved("a repository that is slow to read");

static SLOW: Mutex<Vec<(PathBuf, Instant)>> = Mutex::new(Vec::new());

/// Has every check in `folder` ask at once for a while.
pub(super) fn note_slow(folder: &Path) {
    let mut slow = SLOW.lock().unwrap_or_else(PoisonError::into_inner);
    slow.retain(|(at, since)| at != folder && since.elapsed() < SLOW_FOR);
    slow.push((folder.to_owned(), Instant::now()));
}

/// Whether a check in `folder` took too long a short while ago.
pub(super) fn was_slow(folder: &Path) -> bool {
    let slow = SLOW.lock().unwrap_or_else(PoisonError::into_inner);
    slow.iter()
        .any(|(at, since)| at == folder && since.elapsed() < SLOW_FOR)
}

/// The git program an approved call would start, asked questions that start nothing else.
pub(super) struct Git<'a> {
    program: PathBuf,
    env: &'a [(String, String)],
    folder: PathBuf,
    deadline: Instant,
    left: usize,
}

/// One answer of git.
pub(super) struct Answer {
    pub code: Option<i32>,
    pub out: Vec<u8>,
}

/// Kills a child that is still running when dropped, and waits for it no longer than allowed.
struct Reaped(Option<Child>, Instant);

impl Drop for Reaped {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        let ended = |child: &mut Child| matches!(child.try_wait(), Ok(Some(_)));
        if ended(&mut child) {
            return;
        }
        if let Ok(group) = libc::pid_t::try_from(child.id()) {
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = child.kill();
        while !ended(&mut child) {
            if Instant::now() >= self.1 {
                std::thread::spawn(move || child.wait());
                return;
            }
            std::thread::sleep(Duration::from_micros(50));
        }
    }
}

/// Whether there is something to read, from what `poll` returned.
fn polled(code: libc::c_int) -> Proof<bool> {
    match code {
        0 => Ok(false),
        1.. => Ok(true),
        _ => Err(NO_ANSWER),
    }
}

/// Whether git reported an error, which it may do and still end well with part of an answer.
fn reports_error(said: &[u8]) -> bool {
    said.split(|b| *b == b'\n')
        .any(|line| line.starts_with(b"error:") || line.starts_with(b"fatal:"))
}

impl<'a> Git<'a> {
    /// Prepares questions to `program`, at most one second in all, for a call made in `folder`.
    pub fn new(program: PathBuf, folder: &Path, env: &'a [(String, String)]) -> Proof<Self> {
        if was_slow(folder) {
            return Err(SLOW_REPOSITORY);
        }
        Ok(Self {
            program,
            env,
            folder: folder.to_owned(),
            deadline: Instant::now() + TIME_CAP,
            left: OUTPUT_CAP,
        })
    }

    /// Refuses once the time for one check is used up.
    pub fn in_time(&self) -> Proof<()> {
        if Instant::now() < self.deadline {
            return Ok(());
        }
        note_slow(&self.folder);
        Err(Unproved("a repository that takes too long to read"))
    }

    /// Asks git `words` in `folder` and returns its answer, or refuses after the time or size cap.
    pub fn ask(&mut self, folder: &Path, words: &[&str]) -> Proof<Answer> {
        self.in_time()?;
        let mut command = Command::new(&self.program);
        command.args(["--no-pager", "--no-optional-locks"]);
        for (key, value) in HARMLESS {
            command.args(["-c", &format!("{key}={value}")]);
        }
        let passed = self.env.iter();
        let passed = passed.filter(|(name, _)| PASSED_ON.contains(&name.as_str()));
        command
            .args(words)
            .current_dir(folder)
            .env_clear()
            .envs(passed.map(|(name, value)| (name, value)))
            .envs([
                ("GIT_NO_LAZY_FETCH", "1"),
                ("GIT_OPTIONAL_LOCKS", "0"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_PAGER", "cat"),
                ("LC_ALL", "C"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let child = command.spawn().map_err(|_| NO_ANSWER)?;
        let mut child = Reaped(Some(child), self.deadline);
        let running = child.0.as_mut().ok_or(NO_ANSWER)?;
        let printed = running.stdout.take().ok_or(NO_ANSWER)?;
        let said = running.stderr.take().ok_or(NO_ANSWER)?;
        let [out, said] = self.read_both([OwnedFd::from(printed), OwnedFd::from(said)])?;
        if reports_error(&said) {
            return Err(NO_ANSWER);
        }
        loop {
            match running.try_wait() {
                Ok(Some(status)) => {
                    return Ok(Answer {
                        code: status.code(),
                        out,
                    })
                }
                Ok(None) => {
                    self.in_time()?;
                    std::thread::sleep(Duration::from_micros(50));
                }
                Err(_) => return Err(NO_ANSWER),
            }
        }
    }

    /// Reads two pipes side by side until both end, or refuses after the time or size cap.
    fn read_both(&mut self, pipes: [OwnedFd; 2]) -> Proof<[Vec<u8>; 2]> {
        let mut pipes = pipes.map(|pipe| Some(File::from(pipe)));
        let mut texts = [Vec::new(), Vec::new()];
        let mut chunk = vec![0; 64 << 10];
        while pipes.iter().any(Option::is_some) {
            let left = self.deadline.saturating_duration_since(Instant::now());
            let wait = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
            let mut ready = pipes.each_ref().map(|pipe| libc::pollfd {
                fd: pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            });
            if !polled(unsafe { libc::poll(ready.as_mut_ptr(), 2, wait) })? {
                self.in_time()?;
                continue;
            }
            for ((pipe, text), ready) in pipes.iter_mut().zip(&mut texts).zip(&ready) {
                let Some(file) = pipe.as_mut().filter(|_| ready.revents != 0) else {
                    continue;
                };
                match file.read(&mut chunk) {
                    Ok(0) => *pipe = None,
                    Ok(read) => {
                        self.left = self
                            .left
                            .checked_sub(read)
                            .ok_or(Unproved("a repository too large to read"))?;
                        text.extend_from_slice(&chunk[..read]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return Err(NO_ANSWER),
                }
            }
            self.in_time()?;
        }
        Ok(texts)
    }

    /// Asks git `words` in `folder` and returns what it printed, or refuses when git failed.
    pub fn told(&mut self, folder: &Path, words: &[&str]) -> Proof<Vec<u8>> {
        let answer = self.ask(folder, words)?;
        (answer.code == Some(0))
            .then_some(answer.out)
            .ok_or(NO_ANSWER)
    }
}

/// One setting git reads.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Setting<'a> {
    pub scope: &'a str,
    pub file: Option<&'a Path>,
    pub key: &'a str,
    pub value: Option<&'a str>,
}

impl<'a> Setting<'a> {
    /// Splits the key into its section, its subsection and its name.
    pub fn parts(&self) -> (&'a str, Option<&'a str>, &'a str) {
        let (section, rest) = self.key.split_once('.').unwrap_or((self.key, ""));
        match rest.rsplit_once('.') {
            Some((subsection, name)) => (section, Some(subsection), name),
            None => (section, None, rest),
        }
    }

    /// Whether this is one of the settings each question is asked with.
    pub fn asked_with(&self) -> bool {
        self.scope == "command"
            && self.file.is_none()
            && HARMLESS.contains(&(self.key, self.value.unwrap_or_default()))
    }
}

/// Reads the list `git config --list --show-scope --show-origin -z` prints.
pub(super) fn settings(list: &[u8]) -> Proof<Vec<Setting<'_>>> {
    let odd = Unproved("settings that cannot be read");
    let text = std::str::from_utf8(list).map_err(|_| odd)?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let fields: Vec<&str> = text.strip_suffix('\0').ok_or(odd)?.split('\0').collect();
    let mut out = Vec::with_capacity(fields.len() / 3);
    for field in fields.chunks(3) {
        let [scope, origin, entry] = field else {
            return Err(odd);
        };
        let (key, value) = match entry.split_once('\n') {
            Some((key, value)) => (key, Some(value)),
            None => (*entry, None),
        };
        if !key.contains('.') {
            return Err(odd);
        }
        out.push(Setting {
            scope,
            file: origin.strip_prefix("file:").map(Path::new),
            key,
            value,
        });
    }
    Ok(out)
}

/// Returns the submodule paths in the list `git ls-files -s -z` prints.
pub(super) fn gitlinks(list: &[u8]) -> Proof<Vec<&[u8]>> {
    let odd = Unproved("an index that cannot be read");
    let mut out = Vec::new();
    if list.is_empty() {
        return Ok(out);
    }
    for entry in list.strip_suffix(b"\0").ok_or(odd)?.split(|b| *b == 0) {
        let tab = entry.iter().position(|b| *b == b'\t').ok_or(odd)?;
        match entry.split(|b| *b == b' ').next() {
            Some(b"100644" | b"100755" | b"120000") => {}
            Some(b"160000") => out.push(&entry[tab + 1..]),
            _ => return Err(odd),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list that is cut short or not in git's own form is refused.
    #[test]
    fn only_a_whole_list_of_settings_is_read() {
        let list = b"local\0file:.git/config\0remote.a.b.url\nx\ny\0global\0file:/g\0core.bare\0";
        let read = settings(list).expect("whole");
        assert_eq!(read[0].parts(), ("remote", Some("a.b"), "url"));
        assert_eq!(read[0].value, Some("x\ny"));
        assert_eq!((read[1].scope, read[1].value), ("global", None));
        assert_eq!(read[1].parts(), ("core", None, "bare"));
        assert_eq!(settings(b""), Ok(Vec::new()));
        for cut in [
            &list[..list.len() - 1],
            b"local\0",
            b"local\0file:x\0core\0",
        ] {
            assert!(settings(cut).is_err(), "{cut:?}");
        }
    }

    /// A kind of index entry that is not known, or a list cut short, is refused.
    #[test]
    fn only_a_whole_index_list_is_read() {
        let list = b"100644 ab 0\ta\x00160000 cd 0\tlib x\0";
        assert_eq!(gitlinks(list), Ok(vec![&b"lib x"[..]]));
        assert_eq!(gitlinks(b""), Ok(Vec::new()));
        for odd in [
            &list[..list.len() - 1],
            b"040000 ab 0\tdir/\0",
            b"160000 cd 0 lib\0",
            b"\0",
        ] {
            assert!(gitlinks(odd).is_err(), "{odd:?}");
        }
    }

    /// Returns questions to a script of ours, put in `folder`.
    fn script<'a>(folder: &Path, text: &str) -> Git<'a> {
        use std::os::unix::fs::PermissionsExt;
        let file = folder.join("git");
        std::fs::write(&file, text).expect("file");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("mode");
        Git::new(file, folder, &[]).expect("not slow")
    }

    /// A program that never answers is stopped, and its folder asks at once for a while.
    #[test]
    fn a_program_that_never_answers_is_stopped() {
        let tmp = tempfile::tempdir().expect("tmp");
        let folder = tmp.path();
        let mut git = script(folder, "#!/bin/sh\nexec sleep 600\n");
        let start = Instant::now();
        assert!(git.ask(folder, &["x"]).is_err());
        assert!(start.elapsed() < TIME_CAP * 2);
        note_slow(Path::new("/another/slow/one"));
        for slow in [folder, Path::new("/another/slow/one")] {
            assert!(Git::new(folder.join("git"), slow, &[]).is_err());
        }
    }

    /// An answer that comes with an error is refused, and one with hints or warnings is not.
    #[test]
    fn an_answer_that_comes_with_an_error_is_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let folder = tmp.path();
        for (said, covered) in [
            ("", true),
            ("warning: lazy fetching disabled\\nhint: error: x\\n", true),
            ("error: Could not read ab\\n", false),
            ("warning: x\\nerror: Could not read ab\\n", false),
            ("fatal: x", false),
        ] {
            let text =
                format!("#!/bin/sh\nprintf '100644 ab 0\\ta\\0'\nprintf '{said}' >&2\nexit 0\n");
            let answer = script(folder, &text).told(folder, &["x"]);
            let list = covered.then(|| b"100644 ab 0\ta\0".to_vec());
            assert_eq!(answer.ok(), list, "{said}");
        }
    }

    /// A program that fills both of its pipes is read to the end, and both count.
    #[test]
    fn both_pipes_are_read_together() {
        let tmp = tempfile::tempdir().expect("tmp");
        let folder = tmp.path();
        let fill = "head -c 300000 /dev/zero";
        let text = format!("#!/bin/sh\n{fill} >&2\n{fill}\n{fill} >&2\n{fill}\n");
        let answer = script(folder, &text).told(folder, &["x"]);
        assert_eq!(answer.map(|out| out.len()), Ok(600_000));
        let mut git = script(folder, &format!("#!/bin/sh\n{fill} >&2\n"));
        git.left = 200_000;
        assert!(git.told(folder, &["x"]).is_err(), "errors count as well");
        let mut git = script(folder, "#!/bin/sh\nexec sleep 600 >&-\n");
        let start = Instant::now();
        assert!(git.told(folder, &["x"]).is_err());
        assert!(start.elapsed() < TIME_CAP * 2);
    }

    /// Only the variables git needs to find its settings reach it.
    #[test]
    fn a_question_passes_on_no_other_variable() {
        let tmp = tempfile::tempdir().expect("tmp");
        let env = ["HOME", "ODD", "GIT_TRACE", "BASH_ENV", "PATH"]
            .map(|name| (name.to_owned(), format!("/odd/{name}")));
        let text = "#!/bin/sh\necho \"$HOME $ODD $GIT_TRACE $BASH_ENV $PATH\"\n";
        let mut git = script(tmp.path(), text);
        git.env = &env;
        let answer = git.told(tmp.path(), &["x"]).expect("an answer");
        let text = String::from_utf8_lossy(&answer);
        assert!(text.starts_with("/odd/HOME "), "{text}");
        assert_eq!(text.matches("/odd/").count(), 1, "{text}");
    }

    /// A wait that failed is no answer.
    #[test]
    fn a_failed_wait_asks() {
        assert_eq!((polled(0), polled(1)), (Ok(false), Ok(true)));
        assert!(polled(-1).is_err());
    }
}
