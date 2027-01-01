use std::ffi::OsStr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use super::tail_text;
use crate::git::{failure_message, git_output_in_group, AUTHOR_EMAIL, AUTHOR_NAME};
use crate::merge::config_env;
use crate::store::MergeState;

const SCRATCH_TIMEOUT_SECS: u64 = 600;
const REPO_TIMEOUT_SECS: u64 = 30;
const REMOVE_TRIES: u32 = 5;

/// The user's repository, asked and written only with its hooks and programs turned off.
#[derive(Debug, Clone)]
pub(super) struct Repo {
    pub main: PathBuf,
    pub objects: PathBuf,
}

/// What merging a branch in the scratch repository gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Made {
    Commit(String),
    Aside(MergeState, String),
}

fn run(dir: &Path, args: &[&str], env: &[(String, String)], secs: u64) -> Result<Output, String> {
    let env: Vec<(&str, &OsStr)> = env
        .iter()
        .map(|(k, v)| (k.as_str(), OsStr::new(v.as_str())))
        .collect();
    git_output_in_group(dir, args, &env, secs)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

/// Returns everything a git command said.
fn said(out: &Output) -> String {
    let both = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    tail_text(&both, false)
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

impl Repo {
    /// Opens the repository whose main checkout is `main`.
    pub fn open(main: &Path) -> Result<Self, String> {
        if crate::worktree::main_toplevel(main)? != main {
            return Err(format!(
                "{} is not the main checkout of its repository",
                main.display()
            ));
        }
        let objects = main.join(".git/objects");
        if objects.to_str().is_none_or(|p| p.contains('\n')) {
            return Err(format!(
                "{} has a path the merge queue cannot use",
                main.display()
            ));
        }
        let repo = Self {
            main: main.to_path_buf(),
            objects,
        };
        if text(&repo.ask(&["rev-parse", "--is-shallow-repository"])?) != "false" {
            return Err(format!(
                "{} is a shallow clone, whose history is too short to merge in. Run `git fetch \
                 --unshallow` first.",
                main.display()
            ));
        }
        Ok(repo)
    }

    /// Runs git in the main checkout, which reads or moves refs but never a file of the checkout.
    pub fn run(&self, args: &[&str]) -> Result<Output, String> {
        let mut env = config_env(&[
            pair("core.hooksPath", "/dev/null"),
            pair("core.fsmonitor", "false"),
            pair("protocol.allow", "never"),
        ]);
        env.push(pair("GIT_NO_LAZY_FETCH", "1"));
        env.push(pair("GIT_NO_REPLACE_OBJECTS", "1"));
        run(&self.main, args, &env, REPO_TIMEOUT_SECS)
    }

    /// Runs git in the main checkout and returns its output, failing when git does.
    pub fn ask(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = self.run(args)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(failure_message(&out.stderr))
        }
    }

    /// Returns one setting of the repository or the user.
    fn setting(&self, key: &str) -> Option<String> {
        let out = self.run(&["config", "--get", key]).ok()?;
        let value = text(&out.stdout);
        (out.status.success() && !value.is_empty()).then_some(value)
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

    /// Returns the names that are, or may be, the repository's default branch.
    fn default_branches(&self) -> Result<Vec<String>, String> {
        let listed = self.ask(&[
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "refs/remotes/",
        ])?;
        let mut names: Vec<String> = String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|line| {
                let (name, leads_to) = line.split_once('\0')?;
                let remote = name.strip_suffix("HEAD").filter(|r| r.ends_with('/'))?;
                leads_to.strip_prefix(remote).map(str::to_owned)
            })
            .collect();
        if names.is_empty() {
            if !text(&self.ask(&["remote"])?).is_empty() {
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

    /// Returns where `branch` is checked out, or being rebased or bisected, if anywhere.
    fn in_use(&self, branch: &str) -> Result<Option<String>, String> {
        if let Some(dir) = crate::worktree::checkout_of(&self.main, branch)? {
            return Ok(Some(dir.display().to_string()));
        }
        let git_dir = self.main.join(".git");
        let mut dirs = vec![git_dir.clone()];
        match std::fs::read_dir(git_dir.join("worktrees")) {
            Ok(linked) => {
                for entry in linked {
                    dirs.push(entry.map_err(|e| e.to_string())?.path());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Could not list the worktrees: {e}")),
        }
        let full = format!("refs/heads/{branch}");
        for dir in dirs {
            for file in [
                "rebase-merge/head-name",
                "rebase-apply/head-name",
                "BISECT_START",
            ] {
                let held = std::fs::read_to_string(dir.join(file)).unwrap_or_default();
                if held.trim() == full || held.trim() == branch {
                    return Ok(Some(format!("an unfinished operation ({})", dir.display())));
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
        if let Some(place) = self.in_use(name)? {
            return Err(format!(
                "{name} is checked out in {place}. The queue never changes a checkout: switch it \
                 to another branch first."
            ));
        }
        self.tip(name)
    }

    /// Moves the collecting branch from `before` to `after`, only if it is still at `before`.
    pub fn advance(&self, name: &str, before: &str, after: &str) -> Result<(), String> {
        self.ask(&[
            "update-ref",
            "--no-deref",
            "-m",
            "merge queue: tests passed",
            &format!("refs/heads/{name}"),
            after,
            before,
        ])
        .map(|_| ())
    }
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
        remove_tree(dir)?;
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

    fn git_dir(&self) -> PathBuf {
        self.tree.join(".git")
    }

    /// Runs git in the scratch repository.
    fn run(&self, args: &[&str], more: &[(String, String)]) -> Result<Output, String> {
        let mut env = clean_env();
        env.push(pair("GIT_DIR", &self.git_dir().to_string_lossy()));
        env.extend_from_slice(more);
        run(&self.tree, args, &env, SCRATCH_TIMEOUT_SECS)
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
        let into_repo = pair("GIT_OBJECT_DIRECTORY", &self.repo.objects.to_string_lossy());
        let merged = self.run(
            &["merge-tree", "--write-tree", "--name-only", before, tip],
            &[into_repo.clone(), pair("GIT_ATTR_SOURCE", before)],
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
        let name = self.repo.setting("user.name");
        let email = self.repo.setting("user.email");
        let (name, email) = match (&name, &email) {
            (Some(name), Some(email)) => (name.as_str(), email.as_str()),
            _ => (AUTHOR_NAME, AUTHOR_EMAIL),
        };
        let commit = self.run(
            &[
                "commit-tree",
                tree,
                "-p",
                before,
                "-p",
                tip,
                "-m",
                &format!("Merge branch '{branch}'"),
            ],
            &[
                into_repo,
                pair("GIT_AUTHOR_NAME", name),
                pair("GIT_AUTHOR_EMAIL", email),
                pair("GIT_COMMITTER_NAME", name),
                pair("GIT_COMMITTER_EMAIL", email),
            ],
        )?;
        let id = text(&commit.stdout);
        if commit.status.success() && crate::filediff::is_object_id(&id) {
            Ok(Made::Commit(id))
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
fn clean_env() -> Vec<(String, String)> {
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

/// Removes a folder whatever permissions tests left in it, following no link.
pub(super) fn remove_tree(dir: &Path) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..REMOVE_TRIES {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => last = e.to_string(),
        }
        open_up(dir);
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("Could not remove {}: {last}", dir.display()))
}

/// Lets the owner write every folder under `dir`.
fn open_up(dir: &Path) {
    let mut left = vec![dir.to_path_buf()];
    while let Some(dir) = left.pop() {
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        left.extend(entries.map(|e| e.path()));
    }
}
