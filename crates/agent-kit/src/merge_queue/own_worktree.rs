use std::path::{Path, PathBuf};

use super::claim::write_through;
use super::repo::Repo;
use super::scratch::remove_tree;
use crate::git::OWN_MARK;

/// A linked worktree on a new branch that is made, looked at and removed without the repository's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnWorktree {
    pub main: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub commit: String,
}

impl OwnWorktree {
    /// Returns where the repository keeps the settings of this worktree.
    fn admin(&self, repo: &Repo) -> Result<PathBuf, String> {
        let name = self.path.file_name().ok_or("The worktree has no name")?;
        Ok(repo.worktrees().join(name))
    }

    fn full_branch(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }

    /// Makes the branch and the worktree, and writes the files of the commit there.
    pub fn make(&self) -> Result<(), String> {
        let repo = Repo::open(&self.main)?;
        let admin = self.admin(&repo)?;
        for taken in [&admin, &self.path] {
            if std::fs::symlink_metadata(taken).is_ok() {
                return Err(format!("{} already exists", taken.display()));
            }
        }
        let branch = self.full_branch();
        repo.ask(&["update-ref", "--no-deref", &branch, &self.commit, ""])?;
        let made = self.link(&admin).and_then(|()| {
            let args = ["read-tree", "--reset", "-u", &self.commit];
            repo.ask_in(&self.path, &admin, &args).map(|_| ())
        });
        if made.is_err() {
            let _ = self.unlink(&admin);
            let _ = repo.ask(&["update-ref", "--no-deref", "-d", &branch, &self.commit]);
        }
        made
    }

    /// Makes the worktree's folder and its settings folder, each naming the other.
    fn link(&self, admin: &Path) -> Result<(), String> {
        let text = |path: &Path| {
            path.to_str()
                .filter(|p| !p.contains('\n'))
                .map(str::to_owned)
                .ok_or_else(|| format!("{} is not a name git can keep", path.display()))
        };
        let (place, settings) = (text(&self.path)?, text(admin)?);
        let write = || {
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::create_dir(&self.path)?;
            write_through(&self.path.join(".git"), &format!("gitdir: {settings}\n"))?;
            std::fs::create_dir_all(admin)?;
            for (file, body) in [
                ("gitdir", format!("{place}/.git\n")),
                ("commondir", "../..\n".to_owned()),
                ("HEAD", format!("ref: {}\n", self.full_branch())),
                (OWN_MARK, String::new()),
            ] {
                write_through(&admin.join(file), &body)?;
            }
            Ok(())
        };
        write().map_err(|e: std::io::Error| format!("Could not make {place}: {e}"))
    }

    fn unlink(&self, admin: &Path) -> Result<(), String> {
        remove_tree(&self.path)?;
        remove_tree(admin)
    }

    /// Returns whether the worktree holds the commit's files and nothing else.
    pub fn is_untouched(&self) -> Result<bool, String> {
        let repo = Repo::open(&self.main)?;
        let admin = self.admin(&repo)?;
        if repo.tip(&self.branch)? != self.commit {
            return Ok(false);
        }
        let staged = ["diff-index", "--cached", "--name-only", &self.commit, "--"];
        let changed = ["diff-files", "--name-only", "--ignore-submodules=all"];
        for args in [&staged[..], &changed, &["ls-files", "--others"]] {
            if !repo.ask_in(&self.path, &admin, args)?.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Removes the worktree and keeps its branch.
    pub fn remove(&self) -> Result<(), String> {
        let repo = Repo::open(&self.main)?;
        self.unlink(&self.admin(&repo)?)
    }
}
