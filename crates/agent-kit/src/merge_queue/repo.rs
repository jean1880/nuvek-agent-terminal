use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::claim::{self, Claim};
use super::scratch::{clean_env, pair, run, text};
use crate::git::failure_message;
use crate::merge::config_env;

pub(super) const REPO_TIMEOUT_SECS: u64 = 30;
const LAY_OUT_SECS: u64 = 600;
const VIEW_TRIES: u32 = 100;
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 500 });
const LONGEST_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });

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

/// Why the collecting branch was not moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NotMoved {
    Refused(String),
    Stop(String),
    Cancelled,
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

fn unread(why: std::io::Error) -> String {
    format!("Could not read what is checked out: {why}")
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

    /// Writes the files of `commit` into its new, still empty linked worktree, running no hook or filter.
    pub fn lay_out(&self, commit: &str, worktree: &Path) -> Result<(), String> {
        let unread = |e: std::io::Error| format!("Could not read {}: {e}", worktree.display());
        let link = std::fs::read_to_string(worktree.join(".git")).map_err(unread)?;
        let admin = Path::new(link.trim().strip_prefix("gitdir: ").unwrap_or_default());
        let inside = self.git_dir.join("worktrees");
        if admin.canonicalize().map_err(unread)?.parent() != Some(inside.as_path()) {
            return Err(format!(
                "{} is not a worktree of this repository",
                worktree.display()
            ));
        }
        let mut env = clean_env();
        for (name, at) in [
            ("GIT_DIR", self.view.0.as_path()),
            ("GIT_OBJECT_DIRECTORY", &self.objects),
            ("GIT_WORK_TREE", worktree),
            ("GIT_INDEX_FILE", &admin.join("index")),
        ] {
            env.push(pair(name, &at.to_string_lossy()));
        }
        let out = run(
            worktree,
            &["read-tree", "--reset", "-u", commit],
            &env,
            LAY_OUT_SECS,
        )?;
        out.status
            .success()
            .then_some(())
            .ok_or_else(|| failure_message(&out.stderr))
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

    /// Follows a checkout's HEAD through every symbolic ref, and returns each name on the way.
    fn head_names(&self, dir: &Path) -> std::io::Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        let mut next = self.points_at(&dir.join("HEAD"))?;
        while let Some(name) = next {
            let own = ["refs/worktree/", "refs/bisect/", "refs/rewritten/"]
                .iter()
                .any(|private| name.starts_with(private));
            let file = if own { dir } else { &self.git_dir }.join(&name);
            let safe = Path::new(&name)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
            if !names.insert(name) || !safe {
                break;
            }
            next = self.points_at(&file)?;
        }
        Ok(names)
    }

    /// Returns the ref that the file of a HEAD or a ref points at, if it does.
    fn points_at(&self, file: &Path) -> std::io::Result<Option<String>> {
        if let Ok(link) = std::fs::read_link(file) {
            if link.starts_with("refs") {
                return Ok(Some(link.to_string_lossy().into_owned()));
            }
            let real = file.canonicalize().unwrap_or(link);
            if let Ok(name) = real.strip_prefix(&self.git_dir) {
                return Ok(Some(name.to_string_lossy().into_owned()));
            }
        }
        match std::fs::read(file) {
            Ok(held) => Ok(text(&held)
                .strip_prefix("ref:")
                .map(|name| name.trim().to_owned())),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Returns the settings folder and the place of every checkout but the queues' claims, read from files alone.
    fn checkouts(&self) -> Result<Vec<(PathBuf, String)>, String> {
        let mut checkouts = vec![(self.git_dir.clone(), self.main.display().to_string())];
        let linked = match std::fs::read_dir(self.git_dir.join("worktrees")) {
            Ok(linked) => linked,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(checkouts),
            Err(e) => return Err(unread(e)),
        };
        for entry in linked {
            let dir = entry.map_err(unread)?.path();
            if claim::is_claim(&dir) {
                continue;
            }
            let place = std::fs::read_to_string(dir.join("gitdir")).map_or_else(
                |_| dir.display().to_string(),
                |at| at.trim().trim_end_matches("/.git").to_owned(),
            );
            checkouts.push((dir, place));
        }
        Ok(checkouts)
    }

    /// Returns the place that has branch `name` out, or is rebasing or bisecting it.
    fn holder(&self, name: &str) -> Result<Option<String>, String> {
        let full = format!("refs/heads/{name}");
        for (dir, place) in self.checkouts()? {
            if self.head_names(&dir).map_err(unread)?.contains(&full) {
                return Ok(Some(place));
            }
            for file in [
                "rebase-merge/head-name",
                "rebase-merge/update-refs",
                "rebase-apply/head-name",
                "BISECT_START",
            ] {
                let held = std::fs::read(dir.join(file)).unwrap_or_default();
                let held = String::from_utf8_lossy(&held);
                if held
                    .lines()
                    .any(|line| line.trim() == full || line.trim() == name)
                {
                    return Ok(Some(format!("an unfinished operation ({})", dir.display())));
                }
            }
        }
        Ok(None)
    }

    /// Says where git may be in the middle of a checkout: a lock it holds, or an index it just wrote.
    fn git_at_work(&self) -> Result<Option<String>, String> {
        for (dir, place) in self.checkouts()? {
            for lock in ["index.lock", "HEAD.lock"].map(|lock| dir.join(lock)) {
                if std::fs::symlink_metadata(&lock).is_ok() {
                    return Ok(Some(format!(
                        "{place}. If no git runs there, {} was left by one that was stopped: \
                         delete that file",
                        lock.display()
                    )));
                }
            }
            let written = std::fs::metadata(dir.join("index")).and_then(|index| index.modified());
            if written.is_ok_and(|at| at.elapsed().is_ok_and(|age| age < SETTLE)) {
                return Ok(Some(format!("{place}. Wait until it is done")));
            }
        }
        Ok(None)
    }

    /// Returns the collecting branch's commit, refusing a branch the queue may not move.
    pub fn collecting_tip(&self, name: &str) -> Result<String, String> {
        crate::worktree::precheck_name(name, "collecting branch")?;
        let full = format!("refs/heads/{name}");
        let valid = self.run(&["check-ref-format", &full])?;
        if !valid.status.success() {
            return Err(format!("'{name}' is not a valid branch name"));
        }
        let symbolic = self.run(&["symbolic-ref", "-q", &full])?;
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
        if let Some(place) = self.holder(name)? {
            return Err(checked_out(name, &place));
        }
        let pointers = self.pointers("refs/heads/")?;
        if let Some((alias, _)) = pointers.iter().find(|(_, leads_to)| *leads_to == full) {
            return Err(format!(
                "{alias} points at {name}, and git would let it be checked out while the queue \
                 moves {name}. Collect into another branch."
            ));
        }
        self.tip(name)
    }

    /// Claims the collecting branch once no checkout has it out and git is at work in none.
    fn claim(&self, name: &str, queue: &str, cancel: &AtomicBool) -> Result<Claim, NotMoved> {
        let started = Instant::now();
        loop {
            let claim = Claim::take(&self.git_dir, queue, name).map_err(NotMoved::Stop)?;
            std::thread::sleep(SETTLE);
            let busy = self.git_at_work().map_err(NotMoved::Stop)?;
            if let Some(place) = self.holder(name).map_err(NotMoved::Stop)? {
                return Err(NotMoved::Stop(checked_out(name, &place)));
            }
            let Some(busy) = busy else {
                return Ok(claim);
            };
            drop(claim);
            if cancel.load(Ordering::Relaxed) {
                return Err(NotMoved::Cancelled);
            }
            if started.elapsed() >= LONGEST_WAIT {
                return Err(NotMoved::Stop(format!(
                    "{name} was not moved, because git is at work in {busy}, then start the \
                     queue again."
                )));
            }
            std::thread::sleep(SETTLE);
        }
    }

    /// Moves the collecting branch from `before` to `after` while a claim keeps it from being checked out.
    pub fn advance(
        &self,
        name: &str,
        (before, after): (&str, &str),
        queue: &str,
        cancel: &AtomicBool,
    ) -> Result<(), NotMoved> {
        let _claim = self.claim(name, queue, cancel)?;
        #[cfg(test)]
        BEFORE_MOVE.with(|f| f.borrow().iter().for_each(|f| f()));
        let full = format!("refs/heads/{name}");
        let why = "merge queue: tests passed";
        self.ask(&["update-ref", "--no-deref", "-m", why, &full, after, before])
            .map_err(|why| NotMoved::Refused(self.explained(&full, why)))?;
        #[cfg(test)]
        AFTER_MOVE.with(|f| f.borrow().iter().for_each(|f| f()));
        Ok(())
    }

    /// Adds what to do to git's reason for not moving a ref, when a lock on it is the cause.
    fn explained(&self, full: &str, why: String) -> String {
        let lock = self.git_dir.join(format!("{full}.lock"));
        if std::fs::symlink_metadata(&lock).is_err() {
            return why;
        }
        format!(
            "{full} was not moved, because {} exists. If no git runs in the repository, it was \
             left by one that was stopped: delete that file, then start the queue again.",
            lock.display()
        )
    }
}
