use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;

use super::repo::{Repo, REPO_TIMEOUT_SECS};
use super::tail_text;
use crate::git::{failure_message, git_output_with_app, AUTHOR_EMAIL, AUTHOR_NAME};
use crate::merge::config_env;
use crate::store::MergeState;

const SCRATCH_TIMEOUT_SECS: u64 = 600;
const LEFT: &str = ".left-";
const MAX_ASIDE: u32 = 1000;

/// What merging a branch in the scratch repository gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Made {
    Commit(String),
    Aside(MergeState, String),
}

pub(super) fn run(
    dir: &Path,
    args: &[&str],
    env: &[(String, String)],
    secs: u64,
) -> Result<Output, String> {
    let env: Vec<(&str, &OsStr)> = env
        .iter()
        .map(|(k, v)| (k.as_str(), OsStr::new(v.as_str())))
        .collect();
    git_output_with_app(dir, args, &env, secs)
}

pub(super) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

/// Returns everything a git command said.
pub(super) fn said(out: &Output) -> String {
    let both = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    tail_text(&both, false)
}

pub(super) fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

/// A repository of the queue's own, with none of the user's settings, where a merge is made and tested.
#[derive(Debug)]
pub(super) struct Scratch<'a> {
    repo: &'a Repo,
    pub tree: PathBuf,
}

impl<'a> Scratch<'a> {
    /// Makes an empty scratch repository in `dir`, in place of what was there.
    pub fn fresh(repo: &'a Repo, dir: &Path) -> Result<Self, String> {
        clear(dir)?;
        let tree = dir.join("tree");
        let failed = |e: std::io::Error| format!("Could not make {}: {e}", tree.display());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&tree)
            .map_err(failed)?;
        let scratch = Self { repo, tree };
        let format = text(&repo.ask(&["rev-parse", "--show-object-format"])?);
        let made = run(
            &scratch.tree,
            &[
                "init",
                "-q",
                "--template=",
                &format!("--object-format={format}"),
            ],
            &clean_env(),
            REPO_TIMEOUT_SECS,
        )?;
        if !made.status.success() {
            return Err(failure_message(&made.stderr));
        }
        let info = scratch.git_dir().join("objects/info");
        std::fs::create_dir_all(&info)
            .and_then(|()| {
                std::fs::write(
                    info.join("alternates"),
                    format!("{}\n", repo.objects.display()),
                )
            })
            .map_err(|e| format!("Could not write in {}: {e}", info.display()))?;
        Ok(scratch)
    }

    pub fn git_dir(&self) -> PathBuf {
        self.tree.join(".git")
    }

    /// Runs git in the scratch repository.
    pub fn run(&self, args: &[&str], more: &[(String, String)]) -> Result<Output, String> {
        let mut env = clean_env();
        env.push(pair("GIT_DIR", &self.git_dir().to_string_lossy()));
        env.extend_from_slice(more);
        run(&self.tree, args, &env, SCRATCH_TIMEOUT_SECS)
    }

    /// Returns the setting with which git writes new objects into the real repository.
    pub fn writes_to_repo(&self) -> (String, String) {
        pair("GIT_OBJECT_DIRECTORY", &self.repo.objects.to_string_lossy())
    }

    /// Returns whether `commit` merges exactly `before` and `tip`, in that order.
    pub fn merges(&self, commit: &str, before: &str, tip: &str) -> Result<bool, String> {
        let out = self.run(&["rev-list", "--parents", "-n", "1", commit, "--"], &[])?;
        let wanted = format!("{commit} {before} {tip}");
        Ok(out.status.success() && text(&out.stdout) == wanted)
    }

    /// Returns whether commit `id` can be read.
    pub fn has_commit(&self, id: &str) -> Result<bool, String> {
        Ok(self
            .run(&["cat-file", "-e", &format!("{id}^{{commit}}")], &[])?
            .status
            .success())
    }

    /// Returns whether `older` is `newer` or one of its ancestors, or why git cannot tell.
    pub fn holds(&self, newer: &str, older: &str) -> Result<Result<bool, String>, String> {
        let out = self.run(&["merge-base", "--is-ancestor", older, newer], &[])?;
        Ok(match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failure_message(&out.stderr)),
        })
    }

    /// Commits the merge of `tip` onto `before`, moving no branch.
    pub fn merge(&self, before: &str, tip: &str, branch: &str) -> Result<Made, String> {
        let base = self.run(&["merge-base", before, tip], &[])?;
        if base.status.code() == Some(1) {
            return Ok(Made::Aside(
                MergeState::Unmergeable,
                "The branch has no commit in common with the collecting branch.".to_owned(),
            ));
        }
        let merged = self.run(
            &["merge-tree", "--write-tree", "--name-only", before, tip],
            &[self.writes_to_repo(), pair("GIT_ATTR_SOURCE", before)],
        )?;
        let out = String::from_utf8_lossy(&merged.stdout).into_owned();
        let (tree, told) = out.split_once('\n').unwrap_or((&out, ""));
        match merged.status.code() {
            Some(0) if crate::filediff::is_object_id(tree) => {}
            Some(1) => {
                return Ok(Made::Aside(
                    MergeState::Conflict,
                    tail_text(told.as_bytes(), false),
                ))
            }
            _ => return Ok(Made::Aside(MergeState::Unmergeable, said(&merged))),
        }
        let message = format!("Merge branch '{branch}'");
        self.commit(tree, before, tip, &message).map(Made::Commit)
    }

    /// Commits `tree` as a merge of `before` and `tip`, moving no branch.
    pub fn commit(
        &self,
        tree: &str,
        before: &str,
        tip: &str,
        message: &str,
    ) -> Result<String, String> {
        let name = self.repo.setting("user.name");
        let email = self.repo.setting("user.email");
        let (name, email) = match (&name, &email) {
            (Some(name), Some(email)) => (name.as_str(), email.as_str()),
            _ => (AUTHOR_NAME, AUTHOR_EMAIL),
        };
        let commit = self.run(
            &["commit-tree", tree, "-p", before, "-p", tip, "-m", message],
            &[
                self.writes_to_repo(),
                pair("GIT_AUTHOR_NAME", name),
                pair("GIT_AUTHOR_EMAIL", email),
                pair("GIT_COMMITTER_NAME", name),
                pair("GIT_COMMITTER_EMAIL", email),
            ],
        )?;
        let id = text(&commit.stdout);
        if commit.status.success() && crate::filediff::is_object_id(&id) {
            Ok(id)
        } else {
            Err(failure_message(&commit.stderr))
        }
    }

    fn try_checkout(&self, commit: &str) -> Result<Output, String> {
        self.run(&["checkout", "-q", "--force", "--detach", commit], &[])
    }

    /// Writes the files of `commit`, or says why its content cannot be written.
    pub fn checkout(&self, before: &str, commit: &str) -> Result<Option<String>, String> {
        let out = self.try_checkout(commit)?;
        if out.status.success() {
            return Ok(None);
        }
        let known_good = self.try_checkout(before)?;
        if known_good.status.success() {
            Ok(Some(said(&out)))
        } else {
            Err(failure_message(&known_good.stderr))
        }
    }
}

/// The environment in which git reads no settings but a repository's own.
pub(super) fn clean_env() -> Vec<(String, String)> {
    let mut env = config_env(&[]);
    for (name, value) in [
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_NO_LAZY_FETCH", "1"),
    ] {
        env.push(pair(name, value));
    }
    env
}

/// Gets a folder out of the way: removed, or left beside its place when it cannot be.
pub(super) fn clear(dir: &Path) -> Result<(), String> {
    let Err(why) = remove_tree(dir) else {
        return Ok(());
    };
    tracing::warn!("The merge queue leaves {} behind: {why}", dir.display());
    move_aside(dir)
}

/// Renames a folder to a free name beside it, where [`sweep`] finds it.
fn move_aside(dir: &Path) -> Result<(), String> {
    let aside = (0..MAX_ASIDE)
        .map(|n| PathBuf::from(format!("{}{LEFT}{n}", dir.display())))
        .find(|aside| std::fs::symlink_metadata(aside).is_err())
        .ok_or("Too many scratch folders could not be removed")?;
    std::fs::rename(dir, aside).map_err(|e| format!("Could not move {} aside: {e}", dir.display()))
}

/// Tries again to remove what [`clear`] left beside `dir`.
pub(super) fn sweep(dir: &Path) {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return;
    };
    let left = format!("{}{LEFT}", name.to_string_lossy());
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&left) {
            let _ = remove_tree(&entry.path());
        }
    }
}

/// Removes a folder however deep it is and whatever permissions tests left in it, following no link.
pub(super) fn remove_tree(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(found) if found.is_dir() => {}
        Ok(_) => return std::fs::remove_file(dir).map_err(|e| e.to_string()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    }
    empty_out(dir).map_err(|e| format!("Could not remove {}: {e}", dir.display()))
}

/// Empties and removes `dir`, lifting every folder found below it up to its top so no path grows long.
fn empty_out(dir: &Path) -> std::io::Result<()> {
    let open = |at: &Path| {
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o700))?;
        std::fs::read_dir(at)?
            .map(|entry| entry.and_then(|e| Ok((e.path(), e.file_type()?.is_dir()))))
            .collect::<std::io::Result<Vec<_>>>()
    };
    let mut left = Vec::new();
    for (path, folder) in open(dir)? {
        if folder {
            left.push(path);
        } else {
            std::fs::remove_file(path)?;
        }
    }
    let mut lifted = 0_u64;
    while let Some(at) = left.pop() {
        for (path, folder) in open(&at)? {
            if !folder {
                std::fs::remove_file(path)?;
                continue;
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
            let top = loop {
                let top = dir.join(format!("lifted-{lifted}"));
                lifted += 1;
                if std::fs::symlink_metadata(&top).is_err() {
                    break top;
                }
            };
            std::fs::rename(path, &top)?;
            left.push(top);
        }
        std::fs::remove_dir(at)?;
    }
    std::fs::remove_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Nests `levels` folders with long names in `dir`, innermost first so no path used is long.
    fn nest(dir: &Path, levels: u32, mode: u32) {
        let (inner, outer) = (dir.join("a-folder-with-a-long-name"), dir.join("outer"));
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("file"), "x").unwrap();
        for _ in 0..levels {
            fs::create_dir(&outer).unwrap();
            fs::rename(&inner, outer.join("a-folder-with-a-long-name")).unwrap();
            fs::rename(&outer, &inner).unwrap();
        }
        fs::set_permissions(&inner, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_folder_nested_past_every_limit_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("scratch");
        nest(&dir, 3000, 0o500);
        fs::create_dir(dir.join("lifted-0")).unwrap();
        fs::write(dir.join("lifted-1"), "x").unwrap();
        assert_eq!(remove_tree(&dir), Ok(()));
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn what_is_moved_aside_makes_room_and_is_swept_later() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("queue");
        let other = tmp.path().join("queue-2");
        fs::create_dir(&other).unwrap();
        for _ in 0..2 {
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("file"), "x").unwrap();
            move_aside(&dir).unwrap();
            assert!(!dir.exists());
        }
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 3);
        sweep(&dir);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        assert!(other.exists());
    }
}
