use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

const LOADED: [&str; 4] = ["CLAUDE.md", "CLAUDE.local.md", ".mcp.json", ".claude"];
const LOADED_FILES: usize = 3;

static HELD: Mutex<Option<HashMap<PathBuf, usize>>> = Mutex::new(None);

/// Returns the table of held names and how many locks hold each.
fn table() -> MutexGuard<'static, Option<HashMap<PathBuf, usize>>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The names in a project Claude loads by itself, held by empty folders where nothing is there.
#[derive(Debug, Default)]
pub struct Names {
    all: Vec<PathBuf>,
    held: Vec<PathBuf>,
}

impl Names {
    /// Holds the names in `folder`, refusing one that is a link.
    pub fn hold(folder: &Path) -> Result<Self, String> {
        let mut names = Self::default();
        for (i, name) in LOADED.iter().enumerate() {
            let path = folder.join(name);
            names.one(path, i < LOADED_FILES)?;
        }
        Ok(names)
    }

    /// Returns the paths of every name.
    pub fn all(&self) -> &[PathBuf] {
        &self.all
    }

    /// Holds one name, taking over an empty folder left where only a file belongs.
    fn one(&mut self, path: PathBuf, file: bool) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("{} could not be held: {e}", path.display());
        let mut table = table();
        let table = table.get_or_insert_default();
        let ours = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => {
                return Err(format!(
                    "{} is a link, which the lock cannot keep in place",
                    path.display()
                ));
            }
            Ok(meta) if meta.is_dir() => {
                table.contains_key(&path)
                    || (file && std::fs::read_dir(&path).map_err(failed)?.next().is_none())
            }
            Ok(_) => false,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                std::fs::create_dir(&path).map_err(failed)?;
                true
            }
            Err(e) => return Err(failed(e)),
        };
        if ours {
            *table.entry(path.clone()).or_default() += 1;
            self.held.push(path.clone());
        }
        self.all.push(path);
        Ok(())
    }
}

impl Drop for Names {
    fn drop(&mut self) {
        let mut table = table();
        let table = table.get_or_insert_default();
        for path in &self.held {
            let left = table.get(path).map_or(0, |count| count.saturating_sub(1));
            if left > 0 {
                table.insert(path.clone(), left);
                continue;
            }
            table.remove(path);
            if let Err(e) = std::fs::remove_dir(path) {
                tracing::debug!(path = %path.display(), error = %e, "a held name was not empty");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let folder = std::fs::canonicalize(tmp.path()).expect("real");
        (tmp, folder)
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
        let names = Names::hold(&folder).expect("names");
        assert_eq!(names.all().len(), LOADED.len());
        std::fs::remove_dir(folder.join(".mcp.json")).expect("gone");
        std::fs::write(folder.join(".mcp.json"), "{}").expect("made meanwhile");
        drop(names);
        assert_eq!(
            std::fs::read_to_string(folder.join("CLAUDE.md")).expect("file"),
            "mine"
        );
        assert!(folder.join(".claude").is_dir());
        assert!(folder.join(".mcp.json").is_file());
    }

    #[test]
    fn a_folder_left_by_a_crash_is_taken_over() {
        let (_tmp, folder) = project();
        std::fs::create_dir(folder.join("CLAUDE.md")).expect("dir");
        drop(Names::hold(&folder).expect("names"));
        assert!(!folder.join("CLAUDE.md").exists());
    }

    #[test]
    fn a_link_is_refused_and_leaves_nothing_behind() {
        let (_tmp, folder) = project();
        std::os::unix::fs::symlink("x", folder.join(".claude")).expect("link");
        assert!(Names::hold(&folder).is_err());
        assert!(!folder.join("CLAUDE.md").exists());
    }
}
