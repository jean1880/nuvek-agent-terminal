use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};

use super::scratch::{clean_env, pair, run, text};
use crate::git::failure_message;
use crate::merge::config_env;

pub(super) const REPO_TIMEOUT_SECS: u64 = 30;
const VIEW_TRIES: u32 = 100;

#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_MOVE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_MOVE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// The user's repository, whose refs git reads and moves without ever reading its settings.
#[derive(Debug)]
pub(super) struct Repo {
    pub main: PathBuf,
    pub objects: PathBuf,
    git_dir: PathBuf,
    view: View,
}

/// A git directory of the queue's own over a repository's refs, removed when dropped.
#[derive(Debug)]
struct View(PathBuf);

/// A checkout that has a branch out.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Holder {
    place: String,
    head: Option<String>,
}

/// Why the collecting branch was not moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NotMoved {
    Refused(String),
    Stop(String),
}

impl View {
    /// Makes the view: links to the repository's refs beside settings of the queue's own.
    fn of(git_dir: &Path, format: &str) -> std::io::Result<Self> {
        static MADE: AtomicU64 = AtomicU64::new(0);
        let mut tries = 0;
        let view = loop {
            let n = MADE.fetch_add(1, Ordering::Relaxed);
            let name = format!("agent-terminal-refs-{}-{n}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => break Self(dir),
                Err(e) if e.kind() == ErrorKind::AlreadyExists && tries < VIEW_TRIES => tries += 1,
                Err(e) => return Err(e),
            }
        };
        let dir = &view.0;
        std::fs::create_dir(dir.join("objects"))?;
        for shared in ["refs", "packed-refs"] {
            symlink(git_dir.join(shared), dir.join(shared))?;
        }
        if git_dir.join("logs").is_dir() {
            symlink(git_dir.join("logs"), dir.join("logs"))?;
        }
        std::fs::write(dir.join("HEAD"), "ref: refs/heads/none\n")?;
        std::fs::write(
            dir.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = 1\n\tbare = true\n\tlogAllRefUpdates = true\n\
                 \thooksPath = /dev/null\n\tfsmonitor = false\n[protocol]\n\tallow = never\n\
                 [extensions]\n\tobjectFormat = {format}\n"
            ),
        )?;
        Ok(view)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Returns what a HEAD names: a ref, or nothing when it is detached or gone.
fn head_target(dir: &Path) -> std::io::Result<Option<String>> {
    let head = dir.join("HEAD");
    if let Ok(link) = std::fs::read_link(&head) {
        return Ok(Some(link.to_string_lossy().into_owned()));
    }
    match std::fs::read(&head) {
        Ok(held) => Ok(text(&held)
            .strip_prefix("ref:")
            .map(|name| name.trim().to_owned())),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Returns the commit a checkout's HEAD was last set to, from its log.
fn last_head(dir: &Path) -> Option<String> {
    let log = std::fs::read(dir.join("logs/HEAD")).ok()?;
    let log = String::from_utf8_lossy(&log);
    log.lines()
        .next_back()?
        .split(' ')
        .nth(1)
        .map(str::to_owned)
}

fn checked_out(name: &str, place: &str) -> String {
    format!(
        "{name} is checked out in {place}. The queue never changes a checkout: switch it to \
         another branch first."
    )
}

impl Repo {
    /// Opens the repository whose main checkout is `main`.
    pub fn open(main: &Path) -> Result<Self, String> {
        let git_dir = main.join(".git");
        let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
        let objects = git_dir.join("objects");
        if !main.canonicalize().is_ok_and(|real| real == main)
            || !real_dir(&git_dir)
            || !objects.is_dir()
            || !git_dir.join("refs").is_dir()
        {
            return Err(format!(
                "{} is not the main checkout of its repository",
                main.display()
            ));
        }
        if objects.to_str().is_none_or(|p| p.contains('\n')) {
            return Err(format!(
                "{} has a path the merge queue cannot use",
                main.display()
            ));
        }
        if git_dir.join("reftable").exists() {
            return Err(format!(
                "{} stores its branches as reftables, which the merge queue cannot use",
                main.display()
            ));
        }
        if std::fs::metadata(git_dir.join("shallow")).is_ok_and(|m| m.len() > 0) {
            return Err(format!(
                "{} is a shallow clone, whose history is too short to merge in. Run `git fetch \
                 --unshallow` first.",
                main.display()
            ));
        }
        let failed = |e: std::io::Error| format!("Could not read the branches: {e}");
        let mut repo = Self {
            main: main.to_path_buf(),
            objects,
            view: View::of(&git_dir, "sha1").map_err(failed)?,
            git_dir,
        };
        let format = repo.own_setting("extensions.objectformat")?;
        if let Some(format) = format.filter(|f| f != "sha1") {
            if format != "sha256" {
                return Err(format!("Unknown object format in {}", main.display()));
            }
            repo.view = View::of(&repo.git_dir, &format).map_err(failed)?;
        }
        Ok(repo)
    }

    fn run_with(&self, args: &[&str], env: Vec<(String, String)>) -> Result<Output, String> {
        let mut env = env;
        env.push(pair("GIT_DIR", &self.view.0.to_string_lossy()));
        env.push(pair(
            "GIT_OBJECT_DIRECTORY",
            &self.objects.to_string_lossy(),
        ));
        env.push(pair("GIT_NO_LAZY_FETCH", "1"));
        env.push(pair("GIT_NO_REPLACE_OBJECTS", "1"));
        run(&self.view.0, args, &env, REPO_TIMEOUT_SECS)
    }

    /// Runs git on the repository's refs and objects, with no settings but the queue's own.
    fn run(&self, args: &[&str]) -> Result<Output, String> {
        self.run_with(args, clean_env())
    }

    /// Runs git as [`Self::run`] does and returns its output, failing when git does.
    pub fn ask(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = self.run(args)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(failure_message(&out.stderr))
        }
    }

    /// Looks something up in the repository's settings file, which git reads as plain data.
    fn in_settings(&self, lookup: &[&str]) -> Result<Option<String>, String> {
        let file = self.git_dir.join("config");
        let file = file.to_string_lossy();
        let mut args = vec!["config", "--file", &*file, "--includes"];
        args.extend(lookup);
        let out = self.run(&args)?;
        match out.status.code() {
            Some(0) => Ok(Some(text(&out.stdout))),
            Some(1) => Ok(None),
            _ => Err(failure_message(&out.stderr)),
        }
    }

    fn own_setting(&self, key: &str) -> Result<Option<String>, String> {
        self.in_settings(&["--get", key])
    }

    /// Returns one setting of the repository, or else of the user.
    pub fn setting(&self, key: &str) -> Option<String> {
        let own = self.own_setting(key).ok().flatten();
        own.or_else(|| {
            let out = self
                .run_with(&["config", "--includes", "--get", key], config_env(&[]))
                .ok()?;
            out.status.success().then(|| text(&out.stdout))
        })
        .filter(|value| !value.is_empty())
    }

    /// Returns the commit local branch `name` is at.
    pub fn tip(&self, name: &str) -> Result<String, String> {
        let out = self.run(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}^{{commit}}"),
        ])?;
        let tip = text(&out.stdout);
        if out.status.success() && crate::filediff::is_object_id(&tip) {
            Ok(tip)
        } else {
            Err(format!("There is no branch named {name}"))
        }
    }

    /// Returns each ref under `prefix` with the ref it points at, if it does.
    fn pointers(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        let listed = self.ask(&["for-each-ref", "--format=%(refname)%00%(symref)", prefix])?;
        Ok(String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|line| line.split_once('\0'))
            .filter(|(_, leads_to)| !leads_to.is_empty())
            .map(|(name, leads_to)| (name.to_owned(), leads_to.to_owned()))
            .collect())
    }

    /// Returns the names that are, or may be, the repository's default branch.
    fn default_branches(&self) -> Result<Vec<String>, String> {
        let mut names: Vec<String> = self
            .pointers("refs/remotes/")?
            .iter()
            .filter_map(|(name, leads_to)| {
                let remote = name.strip_suffix("HEAD").filter(|r| r.ends_with('/'))?;
                leads_to.strip_prefix(remote).map(str::to_owned)
            })
            .collect();
        if names.is_empty() {
            let remotes = ["--name-only", "--get-regexp", r"^remote\..+\."];
            if self.in_settings(&remotes)?.is_some() {
                return Err(
                    "Git does not know the default branch of this repository's remote, so the \
                     queue cannot be sure to leave it alone. Run `git remote set-head <remote> \
                     --auto` first."
                        .to_owned(),
                );
            }
            names.extend(self.setting("init.defaultBranch"));
        }
        names.extend(["main", "master"].map(str::to_owned));
        Ok(names)
    }

    /// Returns every name a HEAD can reach `branch` by: its own, and the refs that point at it.
    fn names_of(&self, branch: &str) -> Result<BTreeSet<String>, String> {
        let pointers = self.pointers("refs/heads/")?;
        let mut names = BTreeSet::from([format!("refs/heads/{branch}")]);
        loop {
            let known = names.len();
            for (name, leads_to) in &pointers {
                if names.contains(leads_to) {
                    names.insert(name.clone());
                }
            }
            if names.len() == known {
                return Ok(names);
            }
        }
    }

    /// Returns the checkout that has one of `names` out, or is rebasing or bisecting it, read from files alone.
    fn holder(&self, names: &BTreeSet<String>) -> Result<Option<Holder>, String> {
        let unread = |e: std::io::Error| format!("Could not read what is checked out: {e}");
        let mut checkouts = vec![(self.git_dir.clone(), self.main.display().to_string())];
        match std::fs::read_dir(self.git_dir.join("worktrees")) {
            Ok(linked) => {
                for entry in linked {
                    let dir = entry.map_err(unread)?.path();
                    let place = std::fs::read_to_string(dir.join("gitdir")).map_or_else(
                        |_| dir.display().to_string(),
                        |at| at.trim().trim_end_matches("/.git").to_owned(),
                    );
                    checkouts.push((dir, place));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(unread(e)),
        }
        for (dir, place) in checkouts {
            if head_target(&dir)
                .map_err(unread)?
                .is_some_and(|target| names.contains(&target))
            {
                let head = last_head(&dir);
                return Ok(Some(Holder { place, head }));
            }
            for file in [
                "rebase-merge/head-name",
                "rebase-merge/update-refs",
                "rebase-apply/head-name",
                "BISECT_START",
            ] {
                let held = std::fs::read(dir.join(file)).unwrap_or_default();
                let held = String::from_utf8_lossy(&held);
                if held.lines().any(|line| {
                    names.contains(line.trim())
                        || names.contains(&format!("refs/heads/{}", line.trim()))
                }) {
                    let place = format!("an unfinished operation ({})", dir.display());
                    return Ok(Some(Holder { place, head: None }));
                }
            }
        }
        Ok(None)
    }

    /// Returns the collecting branch's commit, refusing a branch the queue may not move.
    pub fn collecting_tip(&self, name: &str) -> Result<String, String> {
        crate::worktree::precheck_name(name, "collecting branch")?;
        let valid = self.run(&["check-ref-format", &format!("refs/heads/{name}")])?;
        if !valid.status.success() {
            return Err(format!("'{name}' is not a valid branch name"));
        }
        let symbolic = self.run(&["symbolic-ref", "-q", &format!("refs/heads/{name}")])?;
        if symbolic.status.code() != Some(1) {
            return Err(format!(
                "{name} only points at another branch, so the queue does not move it"
            ));
        }
        if self.default_branches()?.iter().any(|d| d == name) {
            return Err(format!(
                "{name} is the default branch, which the queue never changes. Collect into \
                 another branch."
            ));
        }
        if let Some(holder) = self.holder(&self.names_of(name)?)? {
            return Err(checked_out(name, &holder.place));
        }
        self.tip(name)
    }

    /// Sets a branch to `to`, only if it is still at `from`.
    fn set(&self, name: &str, to: &str, from: &str, why: &str) -> Result<(), String> {
        let name = format!("refs/heads/{name}");
        self.ask(&["update-ref", "--no-deref", "-m", why, &name, to, from])
            .map(|_| ())
    }

    /// Moves the collecting branch from `before` to `after`, and back if it was checked out meanwhile.
    pub fn advance(&self, name: &str, before: &str, after: &str) -> Result<(), NotMoved> {
        let names = self.names_of(name).map_err(NotMoved::Stop)?;
        if let Some(holder) = self.holder(&names).map_err(NotMoved::Stop)? {
            return Err(NotMoved::Stop(checked_out(name, &holder.place)));
        }
        #[cfg(test)]
        BEFORE_MOVE.with(|f| f.borrow().iter().for_each(|f| f()));
        self.set(name, after, before, "merge queue: tests passed")
            .map_err(NotMoved::Refused)?;
        #[cfg(test)]
        AFTER_MOVE.with(|f| f.borrow().iter().for_each(|f| f()));
        let Some(holder) = self.holder(&names).map_err(NotMoved::Stop)? else {
            return Ok(());
        };
        if holder.head.as_deref() == Some(after) {
            return Ok(());
        }
        let place = &holder.place;
        Err(NotMoved::Stop(
            match self.set(name, before, after, "merge queue: checked out meanwhile") {
                Ok(()) => format!(
                    "{name} was checked out in {place} while the queue moved it, so it was moved \
                     back. Switch that checkout to another branch, then start the queue again."
                ),
                Err(why) => format!(
                    "{name} was checked out in {place} while the queue moved it, and could not \
                     be moved back: {why}. Its new commit is {after}."
                ),
            },
        ))
    }
}
