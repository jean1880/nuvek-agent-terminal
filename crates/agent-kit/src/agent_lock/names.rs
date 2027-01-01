use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LOADED: [&str; 4] = ["CLAUDE.md", "CLAUDE.local.md", ".mcp.json", ".claude"];
const OUR_MODE: u32 = 0o1700;
const MOST_TRIES: usize = 100;
const BETWEEN_TRIES: Duration = Duration::from_millis(10);

/// The names in a project Claude loads by itself, held by empty folders where nothing is there.
#[derive(Debug, Default)]
pub struct Names {
    all: Vec<PathBuf>,
    held: Vec<Held>,
}

/// A folder at one of the names, open with a shared `flock(2)` that other processes see.
#[derive(Debug)]
struct Held {
    path: PathBuf,
    folder: File,
}

/// Takes or drops a `flock(2)` without waiting.
fn flock(folder: &File, how: libc::c_int) -> std::io::Result<()> {
    if unsafe { libc::flock(folder.as_raw_fd(), how | libc::LOCK_NB) } == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

/// Makes an empty folder with a mode that shows it is a placeholder.
fn make(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().mode(OUR_MODE).create(path)
}

/// Returns what is at a path itself, if anything is.
fn at(path: &Path) -> std::io::Result<Option<Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl Held {
    /// Opens and locks the folder at a path, or returns nothing if that has to be tried again.
    fn take(path: &Path) -> std::io::Result<Option<Self>> {
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path);
        let folder = match opened {
            Ok(folder) => folder,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        match flock(&folder, libc::LOCK_SH) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(BETWEEN_TRIES);
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        let held = Self {
            path: path.to_owned(),
            folder,
        };
        Ok(held.in_place()?.then_some(held))
    }

    /// Returns whether the folder was made to hold a name.
    fn is_ours(&self) -> std::io::Result<bool> {
        Ok(self.folder.metadata()?.mode() & 0o1777 == OUR_MODE)
    }

    /// Returns whether the path still names the folder that is open.
    fn in_place(&self) -> std::io::Result<bool> {
        let ours = self.folder.metadata()?;
        Ok(at(&self.path)?.is_some_and(|m| (m.dev(), m.ino()) == (ours.dev(), ours.ino())))
    }

    /// Removes a placeholder that is empty, still in place and held by nobody else.
    fn let_go(&self) -> std::io::Result<()> {
        if !self.is_ours()? {
            return Ok(());
        }
        flock(&self.folder, libc::LOCK_UN)?;
        flock(&self.folder, libc::LOCK_EX)?;
        if self.in_place()? {
            std::fs::remove_dir(&self.path)?;
        }
        Ok(())
    }
}

impl Names {
    /// Holds the names in `folder`, refusing one that is a link.
    pub fn hold(folder: &Path) -> Result<Self, String> {
        let mut names = Self::default();
        for name in LOADED {
            let path = folder.join(name);
            names.one(&path)?;
            names.all.push(path);
        }
        Ok(names)
    }

    /// Returns the paths of every name.
    pub fn all(&self) -> &[PathBuf] {
        &self.all
    }

    /// Holds one name, making an empty folder where nothing is there.
    fn one(&mut self, path: &Path) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("{} could not be held: {e}", path.display());
        for _ in 0..MOST_TRIES {
            match at(path).map_err(failed)? {
                Some(meta) if meta.is_symlink() => {
                    return Err(format!(
                        "{} is a link, which the lock cannot keep in place",
                        path.display()
                    ));
                }
                Some(meta) if !meta.is_dir() => return Ok(()),
                Some(_) => {}
                None => match make(path) {
                    Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(failed(e)),
                    _ => {}
                },
            }
            if let Some(held) = Held::take(path).map_err(failed)? {
                self.held.push(held);
                return Ok(());
            }
        }
        Err(format!(
            "{} could not be held: another program keeps it locked or keeps changing it",
            path.display()
        ))
    }
}

impl Drop for Names {
    fn drop(&mut self) {
        for held in &self.held {
            if let Err(e) = held.let_go() {
                tracing::debug!(path = %held.path.display(), error = %e, "a held name was left");
            }
            if let Err(e) = flock(&held.folder, libc::LOCK_UN) {
                tracing::debug!(path = %held.path.display(), error = %e, "a name stayed locked");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Child, Command, Stdio};

    const HOLDER: &str = "AGENT_LOCK_TEST_HOLDER";
    const HOLDS: &str = "the names are held";

    fn project() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let folder = std::fs::canonicalize(tmp.path()).expect("real");
        (tmp, folder)
    }

    /// Holds the names of the folder it is given until its input ends, as a process of its own.
    #[test]
    fn another_process_holds_the_names() {
        let Some(folder) = std::env::var_os(HOLDER) else {
            return;
        };
        let names = Names::hold(Path::new(&folder)).expect("names");
        println!("\n{HOLDS}");
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        drop(names);
    }

    /// Starts a second process that holds the names in `folder`.
    fn second_process(folder: &Path) -> Child {
        let mut child = Command::new(std::env::current_exe().expect("exe"))
            .args(["--exact", "--nocapture"])
            .arg("agent_lock::names::tests::another_process_holds_the_names")
            .env(HOLDER, folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("second process");
        let said = BufReader::new(child.stdout.as_mut().expect("stdout"));
        assert!(said.lines().any(|line| line.expect("line") == HOLDS));
        child
    }

    #[test]
    fn a_name_another_process_holds_is_kept_until_that_lets_go() {
        let (_tmp, folder) = project();
        let first = Names::hold(&folder).expect("first");
        let mut second = second_process(&folder);
        drop(first);
        for name in LOADED {
            assert!(folder.join(name).is_dir(), "{name}");
        }
        drop(second.stdin.take());
        assert!(second.wait().expect("ended").success());
        assert_eq!(std::fs::read_dir(&folder).expect("dir").count(), 0);
    }

    #[test]
    fn a_process_that_was_killed_holds_nothing() {
        let (_tmp, folder) = project();
        let mut second = second_process(&folder);
        second.kill().expect("kill");
        second.wait().expect("ended");
        assert!(folder.join(".claude").is_dir());
        drop(Names::hold(&folder).expect("names"));
        assert_eq!(std::fs::read_dir(&folder).expect("dir").count(), 0);
    }

    #[test]
    fn a_name_held_while_others_come_and_go_stays_in_place() {
        let (_tmp, folder) = project();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        let names = Names::hold(&folder).expect("names");
                        for held in &names.held {
                            assert!(held.in_place().expect("place"), "{}", held.path.display());
                        }
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(&folder).expect("dir").count(), 0);
    }

    #[test]
    fn a_missing_name_is_held_until_the_last_lock_lets_go() {
        let (_tmp, folder) = project();
        let first = Names::hold(&folder).expect("first");
        let second = Names::hold(&folder).expect("second");
        drop(first);
        for name in LOADED {
            assert!(folder.join(name).is_dir(), "{name}");
        }
        drop(second);
        assert_eq!(std::fs::read_dir(&folder).expect("dir").count(), 0);
    }

    #[test]
    fn what_the_user_has_there_is_kept() {
        let (_tmp, folder) = project();
        std::fs::write(folder.join("CLAUDE.md"), "mine").expect("file");
        std::fs::create_dir(folder.join(".claude")).expect("dir");
        std::fs::write(folder.join(".claude/settings.json"), "{}").expect("settings");
        let names = Names::hold(&folder).expect("names");
        assert_eq!(names.all().len(), LOADED.len());
        std::fs::remove_dir(folder.join(".mcp.json")).expect("gone");
        std::fs::write(folder.join(".mcp.json"), "{}").expect("made meanwhile");
        std::fs::rename(folder.join("CLAUDE.local.md"), folder.join("moved")).expect("moved");
        std::fs::create_dir(folder.join("CLAUDE.local.md")).expect("another folder");
        drop(names);
        assert_eq!(
            std::fs::read_to_string(folder.join("CLAUDE.md")).expect("file"),
            "mine"
        );
        assert!(folder.join(".claude/settings.json").is_file());
        assert!(folder.join(".mcp.json").is_file());
        assert!(folder.join("CLAUDE.local.md").is_dir());
    }

    #[test]
    fn an_empty_folder_of_the_user_is_kept() {
        let (_tmp, folder) = project();
        for name in LOADED {
            std::fs::create_dir(folder.join(name)).expect("dir");
        }
        drop(Names::hold(&folder).expect("names"));
        for name in LOADED {
            assert!(folder.join(name).is_dir(), "{name}");
        }
        std::os::unix::fs::symlink("x", folder.join("link")).expect("link");
        std::fs::remove_dir(folder.join(".claude")).expect("gone");
        std::fs::rename(folder.join("link"), folder.join(".claude")).expect("link");
        assert!(Names::hold(&folder).is_err());
        assert!(folder.join("CLAUDE.md").is_dir(), "a failed start keeps it");
    }

    #[test]
    fn a_folder_left_by_a_crash_is_taken_over() {
        let (_tmp, folder) = project();
        for name in LOADED {
            make(&folder.join(name)).expect("dir");
        }
        drop(Names::hold(&folder).expect("names"));
        assert_eq!(std::fs::read_dir(&folder).expect("dir").count(), 0);
    }

    #[test]
    fn a_name_another_program_keeps_locked_is_a_failure() {
        let (_tmp, folder) = project();
        let path = folder.join(".claude");
        std::fs::create_dir(&path).expect("dir");
        let other = File::open(&path).expect("open");
        flock(&other, libc::LOCK_EX).expect("locked");
        assert!(Names::hold(&folder).is_err());
        assert!(!folder.join("CLAUDE.md").exists());
        assert!(path.is_dir());
    }

    #[test]
    fn a_link_is_refused_and_leaves_nothing_behind() {
        let (_tmp, folder) = project();
        std::os::unix::fs::symlink("x", folder.join(".claude")).expect("link");
        assert!(Names::hold(&folder).is_err());
        assert!(!folder.join("CLAUDE.md").exists());
    }
}
