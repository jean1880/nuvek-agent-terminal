use std::cell::RefCell;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::git_settings::{Proof, Unproved};

const TIME_CAP: Duration = Duration::from_secs(1);
const SLOW_FOR: Duration = Duration::from_secs(10);
const OUTPUT_CAP: usize = 64 << 20;

pub(super) const HARMLESS: &[(&str, &str)] =
    &[("core.fsmonitor", "false"), ("core.hookspath", "/dev/null")];

const NO_ANSWER: Unproved = Unproved("git gave no answer");

thread_local! {
    static SLOW: RefCell<Option<(PathBuf, Instant)>> = const { RefCell::new(None) };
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

/// Kills and reaps a child that is still running when dropped.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Ok(group) = libc::pid_t::try_from(self.0.id()) {
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl<'a> Git<'a> {
    /// Finds the program that `word` starts for a call in `folder`, outside `workspace`.
    pub fn find(
        word: &str,
        folder: &Path,
        workspace: &Path,
        env: &'a [(String, String)],
    ) -> Proof<Self> {
        let slow = SLOW.with_borrow(|slow| {
            slow.as_ref()
                .is_some_and(|(at, since)| at == folder && since.elapsed() < SLOW_FOR)
        });
        if slow {
            return Err(Unproved("a repository that is slow to read"));
        }
        let program = program(word, env)?;
        let real = |path: &Path| std::fs::canonicalize(path).map_err(|_| NO_ANSWER);
        let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_owned());
        let parent = real(program.parent().unwrap_or(Path::new("/")))?;
        if real(&program)?.starts_with(&workspace) || parent.starts_with(&workspace) {
            return Err(Unproved("a git program inside the workspace"));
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
        SLOW.set(Some((self.folder.clone(), Instant::now())));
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
        command
            .args(words)
            .current_dir(folder)
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .envs([
                ("GIT_NO_LAZY_FETCH", "1"),
                ("GIT_OPTIONAL_LOCKS", "0"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_PAGER", "cat"),
                ("LC_ALL", "C"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = Reaped(command.spawn().map_err(|_| NO_ANSWER)?);
        let mut pipe = child.0.stdout.take().ok_or(NO_ANSWER)?;
        let mut out = Vec::new();
        let mut chunk = vec![0; 64 << 10];
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            let mut ready = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
            if unsafe { libc::poll(&mut ready, 1, wait) } == 0 {
                self.in_time()?;
                continue;
            }
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    self.left = self
                        .left
                        .checked_sub(read)
                        .ok_or(Unproved("a repository too large to read"))?;
                    out.extend_from_slice(&chunk[..read]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err(NO_ANSWER),
            }
            self.in_time()?;
        }
        loop {
            match child.0.try_wait() {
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

    /// Asks git `words` in `folder` and returns what it printed, or refuses when git failed.
    pub fn told(&mut self, folder: &Path, words: &[&str]) -> Proof<Vec<u8>> {
        let answer = self.ask(folder, words)?;
        (answer.code == Some(0))
            .then_some(answer.out)
            .ok_or(NO_ANSWER)
    }
}

/// Returns the file a shell with `env` starts for the word `word`.
fn program(word: &str, env: &[(String, String)]) -> Proof<PathBuf> {
    let unknown = Unproved("a git program that is not known");
    if word.contains('/') {
        let path = PathBuf::from(word);
        return path.is_absolute().then_some(path).ok_or(unknown);
    }
    let named = env.iter().rev().find(|(name, _)| name == "PATH");
    let path = match named {
        Some((_, value)) => value.into(),
        None => std::env::var_os("PATH").ok_or(unknown)?,
    };
    for folder in std::env::split_paths(&path) {
        if !folder.is_absolute() {
            return Err(unknown);
        }
        let file = folder.join(word);
        let runs = |m: std::fs::Metadata| m.is_file() && m.permissions().mode() & 0o111 != 0;
        if std::fs::metadata(&file).is_ok_and(runs) {
            return Ok(file);
        }
    }
    Err(unknown)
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

    /// Only a program outside the workspace, found the way a shell finds it, is asked.
    #[test]
    fn a_program_the_workspace_supplies_is_never_started() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("canon");
        let (inside, outside) = (root.join("ws/bin"), root.join("bin"));
        for folder in [&inside, &outside] {
            std::fs::create_dir_all(folder).expect("dir");
            let file = folder.join("git");
            std::fs::write(&file, "#!/bin/sh\n").expect("file");
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).expect("mode");
        }
        std::os::unix::fs::symlink(inside.join("git"), root.join("git")).expect("link");
        let ws = root.join("ws");
        let show = |path: &Path| path.to_string_lossy().into_owned();
        let found = |word: &str, path: String| {
            let env = [("PATH".to_owned(), path)];
            Git::find(word, &ws, &ws, &env).is_ok()
        };
        let (inner, outer) = (show(&inside), show(&outside));
        assert!(found("git", outer.clone()));
        assert!(found("git", format!("/missing:{outer}:{inner}")));
        assert!(found(&format!("{outer}/git"), String::new()));
        for path in [
            inner.clone(),
            format!("{inner}:{outer}"),
            format!("bin:{outer}"),
            format!(":{outer}"),
            show(&root),
            String::new(),
            "/missing".to_owned(),
        ] {
            assert!(!found("git", path.clone()), "{path}");
        }
        for word in ["./git", "bin/git", &format!("{inner}/git")] {
            assert!(!found(word, outer.clone()), "{word}");
        }
    }

    /// A program that never answers is stopped, and its folder asks at once for a while.
    #[test]
    fn a_program_that_never_answers_is_stopped() {
        let tmp = tempfile::tempdir().expect("tmp");
        let file = tmp.path().join("git");
        std::fs::write(&file, "#!/bin/sh\nexec sleep 600\n").expect("file");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let (word, folder) = (file.to_string_lossy(), Path::new("/"));
        let find = || Git::find(&word, folder, Path::new("/nowhere"), &[]);
        let mut git = find().expect("found");
        assert!(git.ask(folder, &["x"]).is_err());
        assert!(find().is_err());
    }
}
