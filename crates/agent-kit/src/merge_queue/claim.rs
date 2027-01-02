use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const NAME: &str = "agent-terminal-merge-queue-";
const MARK: &str = "agent-terminal-claim";
const MARKED: &str = "made by a merge queue\n";

/// A linked worktree of the queue's own that has a branch out, so git refuses it to every other.
#[derive(Debug)]
pub(super) struct Claim {
    git_dir: PathBuf,
    queue: String,
}

/// Returns where a queue's claim lies while it holds, and where it is made and removed.
fn places(git_dir: &Path, queue: &str) -> (PathBuf, PathBuf) {
    let name = format!("{NAME}{queue}");
    (git_dir.join("worktrees").join(&name), git_dir.join(name))
}

fn remove(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Returns the place that a claim in `dir` names as its worktree: inside its own settings folder, where git makes none.
fn own_place(dir: &Path) -> String {
    format!("{}/.git\n", dir.display())
}

/// Returns whether a queue made the worktree settings folder `dir`, whatever its name.
pub(super) fn is_claim(dir: &Path) -> bool {
    let holds = |file: &str, body: &str| {
        std::fs::read(dir.join(file)).is_ok_and(|held| held == body.as_bytes())
    };
    holds(MARK, MARKED) && holds("gitdir", &own_place(dir))
}

/// Writes a new file whose content is on the disk when this returns.
pub(super) fn write_through(file: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create_new(file)?;
    file.write_all(body.as_bytes())?;
    file.sync_all()
}

/// Ends a queue's claim, also one that a crash left behind.
pub(super) fn release(git_dir: &Path, queue: &str) -> Result<(), String> {
    let (held, apart) = places(git_dir, queue);
    let failed = |e: std::io::Error| {
        format!(
            "Could not let go of the collecting branch: {e}. Delete {} by hand.",
            held.display()
        )
    };
    remove(&apart).map_err(failed)?;
    if std::fs::symlink_metadata(&held).is_ok() && !is_claim(&held) {
        return Err(format!(
            "{} is in the way of the merge queue, which did not make it. Remove that worktree \
             first.",
            held.display()
        ));
    }
    match std::fs::rename(&held, &apart) {
        Ok(()) => remove(&apart).map_err(failed),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(failed(e)),
    }
}

impl Claim {
    /// Claims local branch `branch` for a queue, in one step that git sees whole or not at all.
    pub fn take(git_dir: &Path, queue: &str, branch: &str) -> Result<Self, String> {
        release(git_dir, queue)?;
        let (held, apart) = places(git_dir, queue);
        let make = || {
            std::fs::create_dir(&apart)?;
            for (file, body) in [
                ("HEAD", format!("ref: refs/heads/{branch}\n")),
                ("commondir", "../..\n".to_owned()),
                ("locked", "held for a moment by a merge queue\n".to_owned()),
                ("gitdir", own_place(&held)),
                (MARK, MARKED.to_owned()),
            ] {
                write_through(&apart.join(file), &body)?;
            }
            std::fs::create_dir_all(git_dir.join("worktrees"))?;
            std::fs::rename(&apart, &held)
        };
        let claim = Self {
            git_dir: git_dir.to_path_buf(),
            queue: queue.to_owned(),
        };
        make().map_err(|e| format!("Could not claim {branch} for the merge queue: {e}"))?;
        Ok(claim)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Err(why) = release(&self.git_dir, &self.queue) {
            tracing::warn!("{why}");
        }
    }
}
