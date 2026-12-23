use crate::git::{
    commit_tree, create_ref, git_raw, snapshot_tree, RepoInfo, Skipped, SnapshotOutcome,
    QUERY_TIMEOUT_SECS, REF_ROOT, SNAPSHOT_TIMEOUT_SECS,
};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

/// The working tree pinned before a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    pub refname: String,
    pub commit: String,
    pub tree: String,
    pub untouched: Vec<Skipped>,
}

/// What restoring to a target would do, for the confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub pinned: Pinned,
    pub target: String,
    pub changed: Vec<String>,
    pub deleted: Vec<String>,
    pub protected: Vec<String>,
    pub left: Vec<String>,
}

impl RestorePlan {
    /// Whether the restore would do nothing.
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.deleted.is_empty()
    }

    /// Leaves every changed path `alone` answers for exactly as it is, giving up the undo point when nothing else is left to do.
    pub fn leave(&mut self, repo: &RepoInfo, alone: impl Fn(&str) -> bool) {
        if self.is_empty() {
            return;
        }
        let (left, changed): (Vec<_>, Vec<_>) =
            self.changed.drain(..).partition(|path| alone(path));
        self.changed = changed;
        self.deleted.retain(|path| !left.contains(path));
        self.protected.extend(left.iter().cloned());
        self.left.extend(left);
        if self.is_empty() {
            discard(repo, &self.pinned);
        }
    }
}

/// The paths that differ between two states, a rename giving both names.
pub fn differing(repo: &RepoInfo, from: &str, to: &str) -> Result<HashSet<String>, String> {
    Ok(nul_paths(&names(repo, from, to, None)?)
        .into_iter()
        .collect())
}

/// Of the paths a pin skipped, those the target has, a skipped directory.
pub fn protected_paths(skipped: &[String], target_files: &[String]) -> Vec<String> {
    skipped
        .iter()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .filter(|s| target_files.iter().any(|f| covers(s, f)))
        .collect()
}

/// Whether protected path `p` is, or contains, `path`.
fn covers(p: &str, path: &str) -> bool {
    path == p
        || path
            .strip_prefix(p)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Pathspecs that leave `protected` out of a restore.
fn exclusions(protected: &[String]) -> Vec<String> {
    protected
        .iter()
        .map(|p| format!(":(top,exclude,literal){p}"))
        .collect()
}

const RESTORE_ARG_BYTES: usize = 32 * 1024;

struct PathspecFile(PathBuf);

impl PathspecFile {
    fn create(repo: &RepoInfo, specs: &[String]) -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = repo.git_dir.join("agent-terminal");
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("Could not create the restore pathspec directory: {err}"))?;
        let path = dir.join(format!(
            "pathspec-{}-{}-{}",
            std::process::id(),
            unix_nanos(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|err| format!("Could not create the restore pathspec file: {err}"))?;
        let temp = Self(path);
        for spec in specs {
            file.write_all(spec.as_bytes())
                .and_then(|()| file.write_all(&[0]))
                .map_err(|err| format!("Could not write the restore pathspec file: {err}"))?;
        }
        Ok(temp)
    }
}

impl Drop for PathspecFile {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.0) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("Could not remove the restore pathspec file: {err}");
            }
        }
    }
}

fn restore_files(
    repo: &RepoInfo,
    toplevel: &Path,
    target: &str,
    protected: &[String],
) -> Result<(), String> {
    let mut args: Vec<OsString> = [
        "restore".to_owned(),
        format!("--source={target}"),
        "--worktree".into(),
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let specs: Vec<String> = std::iter::once(":/".into())
        .chain(exclusions(protected))
        .collect();
    let bytes: usize = specs
        .iter()
        .map(|s| s.len() + 1 + std::mem::size_of::<usize>())
        .sum();
    let temp = if bytes > RESTORE_ARG_BYTES {
        Some(PathspecFile::create(repo, &specs)?)
    } else {
        None
    };
    if let Some(temp) = &temp {
        let mut from_file = OsString::from("--pathspec-from-file=");
        from_file.push(&temp.0);
        args.extend([from_file, "--pathspec-file-nul".into()]);
    } else {
        args.push("--".into());
        args.extend(specs.into_iter().map(OsString::from));
    }
    git_raw(toplevel, args, &[], RESTORE_TIMEOUT_SECS)?;
    Ok(())
}

/// Failing once files may already have changed.
pub fn partly_applied(err: &str, pinned: &str) -> String {
    format!(
        "{err}\n\nThe undo may have been partly applied. Your files as they were \
         are kept as commit {pinned}; put them back with:\n\
         git restore --source={pinned} --worktree -- :/"
    )
}

/// Deletes an undo point that turned out not to be needed.
pub fn discard(repo: &RepoInfo, pinned: &Pinned) {
    if let Err(err) = crate::git::delete_ref(repo, &pinned.refname, None) {
        tracing::warn!("Could not delete {}: {err}", pinned.refname);
    }
}

fn nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).to_string())
        .collect()
}

fn nul_paths_raw(bytes: &[u8]) -> Vec<PathBuf> {
    bytes
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(OsStr::from_bytes(p)))
        .collect()
}

fn unix_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// Pins the working tree as it is now, under a ref of its own.
pub fn pin(repo: &RepoInfo, key: u64) -> Result<Pinned, String> {
    let snapshot = match snapshot_tree(repo, &format!("restore-{key}-{}", unix_nanos()))? {
        SnapshotOutcome::Taken(snapshot) => snapshot,
        SnapshotOutcome::Busy => {
            return Err("Git is busy in this repository; try again in a moment".to_string())
        }
    };
    let message = format!("pre-restore · tab {key}");
    let commit = commit_tree(repo, &snapshot.tree, repo.head.as_deref(), &message)?;
    let refname = format!("{REF_ROOT}/{key}/pre-restore-{}", unix_nanos());
    create_ref(repo, &refname, &commit)?;
    Ok(Pinned {
        refname,
        commit,
        tree: snapshot.tree,
        untouched: snapshot.skipped,
    })
}

fn names(repo: &RepoInfo, from: &str, to: &str, filter: Option<&str>) -> Result<Vec<u8>, String> {
    let mut args: Vec<String> = ["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff"]
        .map(String::from)
        .to_vec();
    if let Some(filter) = filter {
        args.push(filter.to_string());
    }
    args.extend([from.to_string(), to.to_string()]);
    git_raw(&repo.toplevel, args, &[], SNAPSHOT_TIMEOUT_SECS)
}

fn ignored_in_target(repo: &RepoInfo, target_set: &HashSet<&[u8]>) -> Result<Vec<String>, String> {
    let ignored = git_raw(
        &repo.toplevel,
        [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ],
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    Ok(ignored
        .split(|b| *b == 0)
        .filter(|path| target_set.contains(path))
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

/// Pins the working tree and works out what restoring to `target` would do.
pub fn prepare(repo: &RepoInfo, key: u64, target: &str) -> Result<RestorePlan, String> {
    let mut pinned = pin(repo, key)?;
    let target_listing = git_raw(
        &repo.toplevel,
        ["ls-tree", "-r", "--name-only", "-z", target],
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    let target_files = nul_paths(&target_listing);
    let target_set = target_listing
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .collect();
    pinned.untouched.extend(
        ignored_in_target(repo, &target_set)?
            .into_iter()
            .map(|path| Skipped {
                path,
                reason: crate::git::SkipReason::IgnoredNow,
            }),
    );
    if let Some(odd) = pinned
        .untouched
        .iter()
        .find(|s| s.path.contains(char::REPLACEMENT_CHARACTER))
    {
        discard(repo, &pinned);
        return Err(format!(
            "{} has a name that is not valid UTF-8 and is not captured by checkpoints, \
             so undo cannot guarantee to leave it alone. Rename or remove it, then try again.",
            odd.path
        ));
    }
    let skipped: Vec<String> = pinned.untouched.iter().map(|s| s.path.clone()).collect();
    let protected = protected_paths(&skipped, &target_files);
    let changed: Vec<String> = nul_paths(&names(repo, &pinned.commit, target, None)?)
        .into_iter()
        .filter(|path| !protected.iter().any(|p| covers(p, path)))
        .collect();
    let deleted = nul_paths(&names(
        repo,
        target,
        &pinned.commit,
        Some("--diff-filter=A"),
    )?);
    if changed.is_empty() && deleted.is_empty() {
        discard(repo, &pinned);
    }
    Ok(RestorePlan {
        pinned,
        target: target.to_string(),
        changed,
        deleted,
        protected,
        left: Vec::new(),
    })
}

const RESTORE_TIMEOUT_SECS: u64 = 120;

const LISTED_PATHS: usize = 30;

/// Returns the confirmation's text.
pub fn summary(plan: &RestorePlan, to: &str, mid_turn: bool) -> String {
    let deleted: std::collections::HashSet<&str> =
        plan.deleted.iter().map(String::as_str).collect();
    let restored = plan.changed.len() - plan.deleted.len().min(plan.changed.len());
    let mut text = String::new();
    if mid_turn {
        text.push_str(
            "The session in this tab looks busy. Anything it writes after this is \
             confirmed is not covered by the undo.\n\n",
        );
    }
    text.push_str(&format!(
        "Puts {restored} file(s) back to {to}, and deletes {} file(s) made since.\n\n",
        plan.deleted.len()
    ));
    for path in plan.changed.iter().take(LISTED_PATHS) {
        let mark = if deleted.contains(path.as_str()) {
            "−"
        } else {
            "~"
        };
        text.push_str(&format!("{mark} {path}\n"));
    }
    if plan.changed.len() > LISTED_PATHS {
        text.push_str(&format!(
            "… and {} more\n",
            plan.changed.len() - LISTED_PATHS
        ));
    }
    if !plan.left.is_empty() {
        text.push_str(&format!(
            "\nLeft as they are because another thread changed them or may have: \
             {} file(s), such as {}.\n",
            plan.left.len(),
            plan.left
                .iter()
                .take(5)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for (ignored_now, wording) in [
        (
            false,
            "Left exactly as they are, since checkpoints never capture them",
        ),
        (true, "Left as they are because git now ignores them"),
    ] {
        let paths: Vec<&str> = plan
            .pinned
            .untouched
            .iter()
            .filter(|s| (s.reason == crate::git::SkipReason::IgnoredNow) == ignored_now)
            .map(|s| s.path.as_str())
            .collect();
        if !paths.is_empty() {
            text.push_str(&format!(
                "\n{wording}: {} file(s), such as {}.\n",
                paths.len(),
                paths.iter().take(5).copied().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    text.push_str(
        "\nCommits and staged changes are not touched. The files as they are now \
         are kept first, so Undo afterwards puts them back.",
    );
    text
}

/// Returns `rel` inside `toplevel`, or `None` if it could lead anywhere else.
pub fn contained(toplevel: &Path, rel: &Path) -> Option<PathBuf> {
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    let name = rel.file_name()?;
    let parent = toplevel.join(rel.parent().unwrap_or(Path::new("")));
    let parent = parent.canonicalize().ok()?;
    parent.starts_with(toplevel).then(|| parent.join(name))
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub mismatched: Vec<String>,
    pub refused: Vec<String>,
}

/// Puts the working tree back to `plan.target`.
pub fn apply(repo: &RepoInfo, plan: &RestorePlan) -> Result<Restored, String> {
    let toplevel = repo
        .toplevel
        .canonicalize()
        .map_err(|err| format!("Could not resolve {}: {err}", repo.toplevel.display()))?;

    match snapshot_tree(repo, &format!("recheck-{}", unix_nanos()))? {
        SnapshotOutcome::Taken(now) if now.tree == plan.pinned.tree => {}
        SnapshotOutcome::Taken(_) => {
            return Err(
                "Files changed after this undo was prepared, so nothing was restored. \
                 Wait for the session to finish, then try again."
                    .to_string(),
            )
        }
        SnapshotOutcome::Busy => {
            return Err("Git is busy in this repository; nothing was restored".to_string())
        }
    }

    restore_checked(repo, plan, &toplevel).map_err(|err| partly_applied(&err, &plan.pinned.commit))
}

fn restore_checked(
    repo: &RepoInfo,
    plan: &RestorePlan,
    toplevel: &Path,
) -> Result<Restored, String> {
    let toplevel = toplevel.to_path_buf();
    restore_files(repo, &toplevel, &plan.target, &plan.protected)?;

    let added = git_raw(
        &toplevel,
        [
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=A",
            plan.target.as_str(),
            plan.pinned.commit.as_str(),
        ],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    let mut refused = Vec::new();
    let mut emptied = Vec::new();
    for rel in nul_paths_raw(&added) {
        let name = rel.to_string_lossy();
        if plan.protected.iter().any(|p| covers(p, &name)) {
            continue;
        }
        let Some(path) = contained(&toplevel, &rel) else {
            refused.push(rel.display().to_string());
            continue;
        };
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(_) => {}
            Err(_) => continue,
        }
        std::fs::remove_file(&path)
            .map_err(|err| format!("Could not delete {}: {err}", rel.display()))?;
        if let Some(parent) = path.parent() {
            emptied.push(parent.to_path_buf());
        }
    }
    emptied.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for mut dir in emptied {
        while dir != toplevel && dir.starts_with(&toplevel) && std::fs::remove_dir(&dir).is_ok() {
            if !dir.pop() {
                break;
            }
        }
    }

    let after = match snapshot_tree(repo, &format!("verify-{}", unix_nanos()))? {
        SnapshotOutcome::Taken(snapshot) => snapshot.tree,
        SnapshotOutcome::Busy => {
            return Err("Git became busy before the result could be checked".to_string())
        }
    };
    let target_tree = format!("{}^{{tree}}", plan.target);
    let target_listing = git_raw(
        &toplevel,
        ["ls-tree", "-r", "--name-only", "-z", plan.target.as_str()],
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    let target_set = target_listing
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .collect();
    let ignored = ignored_in_target(repo, &target_set)?;
    let excluded: HashSet<&str> = plan
        .protected
        .iter()
        .chain(&ignored)
        .map(String::as_str)
        .collect();
    let mismatched = nul_paths(&names(repo, &target_tree, &after, None)?)
        .into_iter()
        .filter(|path| {
            !excluded.contains(path.as_str())
                && !path
                    .match_indices('/')
                    .any(|(end, _)| excluded.contains(&path[..end]))
        })
        .collect();
    Ok(Restored {
        mismatched,
        refused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_says_what_changes_what_goes_and_what_stays() {
        use crate::git::SkipReason;
        let plan = RestorePlan {
            pinned: Pinned {
                refname: "r".into(),
                commit: "c".into(),
                tree: "t".into(),
                untouched: vec![Skipped {
                    path: ".env".into(),
                    reason: SkipReason::Secret,
                }],
            },
            target: "x".into(),
            changed: vec!["a.rs".into(), "new.rs".into()],
            deleted: vec!["new.rs".into()],
            protected: Vec::new(),
            left: Vec::new(),
        };
        let text = summary(&plan, "how they were before the last turn", false);
        assert!(text.starts_with(
            "Puts 1 file(s) back to how they were before the last turn, and deletes 1 file(s)"
        ));
        assert!(text.contains("~ a.rs\n"));
        assert!(text.contains("− new.rs\n"));
        assert!(text.contains("never capture them: 1 file(s), such as .env."));
        assert!(!text.contains("looks busy"));
        assert!(summary(&plan, "x", true).starts_with("The session in this tab looks busy"));

        let many = RestorePlan {
            changed: (0..LISTED_PATHS + 4).map(|i| format!("f{i}")).collect(),
            deleted: Vec::new(),
            ..plan
        };
        assert!(summary(&many, "x", false).contains("… and 4 more\n"));
    }

    #[test]
    fn the_summary_distinguishes_files_ignored_now_from_files_never_captured() {
        let plan = RestorePlan {
            pinned: Pinned {
                refname: "r".into(),
                commit: "c".into(),
                tree: "t".into(),
                untouched: vec![
                    Skipped {
                        path: "data.bin".into(),
                        reason: crate::git::SkipReason::IgnoredNow,
                    },
                    Skipped {
                        path: ".env".into(),
                        reason: crate::git::SkipReason::Secret,
                    },
                ],
            },
            target: "x".into(),
            changed: vec!["a.rs".into()],
            deleted: Vec::new(),
            protected: vec!["data.bin".into()],
            left: vec!["theirs.rs".into()],
        };
        let text = summary(&plan, "the checkpoint", false);
        assert!(text.contains(
            "Left as they are because git now ignores them: 1 file(s), such as data.bin."
        ));
        assert!(text.contains("never capture them: 1 file(s), such as .env."));
    }

    #[test]
    fn skipped_paths_the_target_has_are_protected() {
        let target: Vec<String> = ["a.rs", "big.bin", "vendor/x/lib.rs", "vendorish.rs"]
            .map(String::from)
            .to_vec();
        let skipped: Vec<String> = [".env", "big.bin", "vendor/x/"].map(String::from).to_vec();
        assert_eq!(
            protected_paths(&skipped, &target),
            vec!["big.bin".to_string(), "vendor/x".to_string()]
        );
        assert!(covers("vendor/x", "vendor/x/lib.rs"));
        assert!(!covers("vendor", "vendorish.rs"));
    }

    #[test]
    fn a_failure_after_files_changed_names_the_way_back() {
        let text = partly_applied("git restore did not finish within 120s", "abc123");
        assert!(text.contains("partly applied"));
        assert!(text.contains("git restore --source=abc123 --worktree -- :/"));
    }

    #[test]
    fn only_plain_relative_paths_are_contained() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(top.join("src")).unwrap();
        assert_eq!(
            contained(&top, Path::new("src/a.rs")),
            Some(top.join("src/a.rs"))
        );
        assert_eq!(contained(&top, Path::new("a.rs")), Some(top.join("a.rs")));
        assert_eq!(contained(&top, Path::new("../escape")), None);
        assert_eq!(contained(&top, Path::new("src/../../escape")), None);
        assert_eq!(contained(&top, Path::new("/etc/passwd")), None);
        assert_eq!(contained(&top, Path::new("gone/a.rs")), None);
    }

    #[test]
    fn a_symlinked_directory_out_of_the_tree_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path(), top.join("link")).unwrap();
        assert_eq!(contained(&top, Path::new("link/victim.txt")), None);
        assert_eq!(contained(&top, Path::new("link")), Some(top.join("link")));
    }

    mod repo {
        use super::super::*;
        use crate::git::discover;
        use crate::test_support::{git as sh, git_or_skip, init_repo_at};
        use std::fs;

        fn new_repo() -> Option<tempfile::TempDir> {
            if !git_or_skip() {
                return None;
            }
            let dir = tempfile::tempdir().unwrap();
            init_repo_at(
                dir.path(),
                &[("keep.txt", b"v1\n"), ("doomed.txt", b"tracked\n")],
            );
            Some(dir)
        }

        #[test]
        fn an_ignored_file_present_now_is_left_alone() {
            use crate::git::{take_checkpoint, CheckpointOutcome};
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            fs::write(dir.join("data.bin"), "captured\n").unwrap();
            let CheckpointOutcome::Created(cp, _) = take_checkpoint(&repo, 8, "t").unwrap() else {
                panic!("expected a checkpoint");
            };
            fs::write(dir.join(".git/info/exclude"), "data.bin\n").unwrap();
            fs::write(dir.join("data.bin"), "ignored now, never pinned\n").unwrap();
            fs::write(dir.join("keep.txt"), "later\n").unwrap();
            let index = fs::read(&repo.index).unwrap();
            let plan = prepare(&repo, 8, &cp.commit).unwrap();
            let done = apply(&repo, &plan).unwrap();
            assert_eq!(
                fs::read_to_string(dir.join("data.bin")).unwrap(),
                "ignored now, never pinned\n"
            );
            assert!(done.mismatched.is_empty());
            assert_eq!(plan.protected, vec!["data.bin"]);
            assert!(!plan.changed.iter().any(|p| p == "data.bin"));
            assert!(plan
                .pinned
                .untouched
                .iter()
                .any(|s| s.path == "data.bin" && s.to_string().contains("ignored now")));
            let text = summary(&plan, "the checkpoint", false);
            assert!(
                text.contains("Left as they are because git now ignores them")
                    && text.contains("data.bin")
            );
            assert_eq!(fs::read(&repo.index).unwrap(), index);
            let back = prepare(&repo, 8, &plan.pinned.commit).unwrap();
            apply(&repo, &back).unwrap();
            assert_eq!(
                fs::read_to_string(dir.join("data.bin")).unwrap(),
                "ignored now, never pinned\n"
            );
            assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "later\n");
        }

        #[test]
        fn an_ignored_file_absent_now_is_restored() {
            use crate::git::{take_checkpoint, CheckpointOutcome};
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            fs::write(dir.join("data.bin"), "captured\n").unwrap();
            let CheckpointOutcome::Created(cp, _) = take_checkpoint(&repo, 8, "t").unwrap() else {
                panic!("expected a checkpoint");
            };
            fs::write(dir.join(".git/info/exclude"), "data.bin\n").unwrap();
            fs::remove_file(dir.join("data.bin")).unwrap();
            let plan = prepare(&repo, 8, &cp.commit).unwrap();
            assert!(plan.protected.is_empty());
            let done = apply(&repo, &plan).unwrap();
            assert!(done.mismatched.is_empty(), "{:?}", done.mismatched);
            assert_eq!(
                fs::read_to_string(dir.join("data.bin")).unwrap(),
                "captured\n"
            );
        }

        #[test]
        fn thousands_of_protected_files_restore_without_an_oversized_argv() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let prefix = format!(
                "ignored/{}/{}/{}/",
                "a".repeat(100),
                "b".repeat(100),
                "c".repeat(100)
            );
            fs::create_dir_all(dir.join(&prefix)).unwrap();
            let files: Vec<String> = (0..5000)
                .map(|i| format!("{prefix}{i:04}-{}", "x".repeat(170)))
                .collect();
            for path in &files {
                fs::write(dir.join(path), "captured\n").unwrap();
            }
            let tracked = format!("{prefix}tracked.txt");
            fs::write(dir.join(&tracked), "tracked target\n").unwrap();
            sh(dir, &["add", "--", "ignored"]);
            let repo = discover(dir).unwrap().unwrap();
            let target = pin(&repo, 8).unwrap();
            sh(dir, &["rm", "--cached", "-q", "-r", "--", "ignored"]);
            fs::write(dir.join(".git/info/exclude"), "ignored/\n").unwrap();
            sh(dir, &["add", "-f", "--", &tracked]);
            fs::write(dir.join(&tracked), "tracked current\n").unwrap();
            for path in &files {
                fs::write(dir.join(path), "ignored current\n").unwrap();
            }
            fs::write(dir.join("keep.txt"), "later\n").unwrap();
            let index = fs::read(&repo.index).unwrap();
            let plan = prepare(&repo, 8, &target.commit).unwrap();
            assert_eq!(plan.protected.len(), files.len());
            let done = apply(&repo, &plan).unwrap();
            assert!(done.mismatched.is_empty());
            for path in &files {
                assert_eq!(
                    fs::read_to_string(dir.join(path)).unwrap(),
                    "ignored current\n"
                );
            }
            assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "v1\n");
            assert_eq!(
                fs::read_to_string(dir.join(&tracked)).unwrap(),
                "tracked target\n"
            );
            assert_eq!(fs::read(&repo.index).unwrap(), index);
            assert!(fs::read_dir(repo.git_dir.join("agent-terminal"))
                .unwrap()
                .next()
                .is_none());
        }

        #[test]
        fn restore_pathspec_files_are_private_literal_and_cleaned_after_errors() {
            use std::os::unix::fs::PermissionsExt;
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            let specs = vec![
                ":/".into(),
                ":(top,exclude,literal)odd *name\n-dash.txt".into(),
            ];
            let path;
            {
                let temp = PathspecFile::create(&repo, &specs).unwrap();
                path = temp.0.clone();
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(
                    fs::read(&path).unwrap(),
                    b":/\0:(top,exclude,literal)odd *name\n-dash.txt\0"
                );
            }
            assert!(!path.exists());
            let protected: Vec<String> = (0..2000).map(|i| format!("protected-{i}")).collect();
            let err = restore_files(&repo, tmp.path(), "not-a-revision", &protected).unwrap_err();
            assert!(!err.is_empty());
            assert!(fs::read_dir(repo.git_dir.join("agent-terminal"))
                .unwrap()
                .next()
                .is_none());
        }

        #[test]
        fn a_force_added_ignored_file_is_pinned_and_restored() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            fs::write(dir.join(".git/info/exclude"), "data.bin\n").unwrap();
            fs::write(dir.join("data.bin"), "force added\n").unwrap();
            sh(dir, &["add", "-f", "--", "data.bin"]);
            let repo = discover(dir).unwrap().unwrap();
            let target = pin(&repo, 8).unwrap();
            fs::write(dir.join("data.bin"), "pinned current\n").unwrap();
            let plan = prepare(&repo, 8, &target.commit).unwrap();
            assert!(plan.protected.is_empty());
            let done = apply(&repo, &plan).unwrap();
            assert!(done.mismatched.is_empty());
            assert_eq!(
                fs::read_to_string(dir.join("data.bin")).unwrap(),
                "force added\n"
            );
            let back = prepare(&repo, 8, &plan.pinned.commit).unwrap();
            apply(&repo, &back).unwrap();
            assert_eq!(
                fs::read_to_string(dir.join("data.bin")).unwrap(),
                "pinned current\n"
            );
        }

        #[test]
        fn files_left_alone_are_neither_restored_nor_deleted() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            let head = sh(dir, &["rev-parse", "HEAD"]);
            for path in ["keep.txt", "mine.txt", "theirs.txt"] {
                fs::write(dir.join(path), "later\n").unwrap();
            }
            let mut plan = prepare(&repo, 4, &head).unwrap();
            plan.leave(&repo, |path| path != "mine.txt");
            assert_eq!(plan.changed, ["mine.txt"]);
            assert_eq!(plan.deleted, ["mine.txt"]);
            assert_eq!(plan.left, ["keep.txt", "theirs.txt"]);
            assert!(summary(&plan, "x", false).contains("2 file(s), such as keep.txt, theirs.txt"));
            let done = apply(&repo, &plan).unwrap();
            assert!(done.mismatched.is_empty(), "{done:?}");
            assert!(!dir.join("mine.txt").exists());
            for path in ["keep.txt", "theirs.txt"] {
                assert_eq!(fs::read_to_string(dir.join(path)).unwrap(), "later\n");
            }
            assert_eq!(
                differing(&repo, &plan.pinned.commit, &head).unwrap().len(),
                3
            );

            let mut none = prepare(&repo, 4, &head).unwrap();
            none.leave(&repo, |_| true);
            assert!(none.is_empty());
            let gone = std::process::Command::new("git")
                .args(["-C", &dir.to_string_lossy(), "rev-parse", "-q", "--verify"])
                .arg(&none.pinned.refname)
                .output()
                .unwrap();
            assert!(!gone.status.success(), "its undo point is given up");
        }

        #[test]
        fn a_restore_round_trips_and_its_pin_undoes_it() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            let head = sh(dir, &["rev-parse", "HEAD"]);
            let index_before = fs::read(&repo.index).unwrap();

            fs::write(dir.join("keep.txt"), "v2\n").unwrap();
            fs::remove_file(dir.join("doomed.txt")).unwrap();
            fs::create_dir_all(dir.join("new/deep")).unwrap();
            fs::write(dir.join("new/deep/file.txt"), "added\n").unwrap();
            fs::write(dir.join(".env"), "TOKEN=x\n").unwrap();

            let plan = prepare(&repo, 4, &head).unwrap();
            assert!(plan
                .pinned
                .refname
                .starts_with("refs/agent-terminal/4/pre-restore-"));
            assert!(plan.changed.contains(&"keep.txt".to_string()));
            assert_eq!(plan.deleted, vec!["new/deep/file.txt".to_string()]);
            assert!(plan.pinned.untouched.iter().any(|s| s.path == ".env"));

            let done = apply(&repo, &plan).unwrap();
            assert!(done.mismatched.is_empty(), "{:?}", done.mismatched);
            assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "v1\n");
            assert_eq!(
                fs::read_to_string(dir.join("doomed.txt")).unwrap(),
                "tracked\n"
            );
            assert!(!dir.join("new").exists(), "emptied directories go too");
            assert_eq!(fs::read_to_string(dir.join(".env")).unwrap(), "TOKEN=x\n");
            assert_eq!(sh(dir, &["rev-parse", "HEAD"]), head);
            assert_eq!(fs::read(&repo.index).unwrap(), index_before);

            let back = prepare(&repo, 4, &plan.pinned.commit).unwrap();
            let done = apply(&repo, &back).unwrap();
            assert!(done.mismatched.is_empty(), "{:?}", done.mismatched);
            assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "v2\n");
            assert!(!dir.join("doomed.txt").exists());
            assert_eq!(
                fs::read_to_string(dir.join("new/deep/file.txt")).unwrap(),
                "added\n"
            );
        }

        #[test]
        fn a_change_after_preparing_stops_the_restore() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            let head = sh(dir, &["rev-parse", "HEAD"]);
            fs::write(dir.join("keep.txt"), "v2\n").unwrap();
            let plan = prepare(&repo, 3, &head).unwrap();
            fs::write(dir.join("keep.txt"), "v3, not pinned\n").unwrap();
            let err = apply(&repo, &plan).unwrap_err();
            assert!(err.contains("nothing was restored"), "{err}");
            assert_eq!(
                fs::read_to_string(dir.join("keep.txt")).unwrap(),
                "v3, not pinned\n"
            );
        }

        #[test]
        fn the_pin_is_kept_when_there_is_something_to_undo_and_dropped_when_not() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            let head = sh(tmp.path(), &["rev-parse", "HEAD"]);
            let plan = prepare(&repo, 2, &head).unwrap();
            assert!(plan.changed.is_empty());
            let listed = sh(tmp.path(), &["for-each-ref", "refs/agent-terminal/2/"]);
            assert!(!listed.contains("pre-restore-"), "{listed}");

            fs::write(tmp.path().join("keep.txt"), "v2\n").unwrap();
            let plan = prepare(&repo, 2, &head).unwrap();
            assert!(!plan.changed.is_empty());
            let listed = sh(tmp.path(), &["for-each-ref", "refs/agent-terminal/2/"]);
            assert!(listed.contains("pre-restore-"), "{listed}");
            discard(&repo, &plan.pinned);
            let listed = sh(tmp.path(), &["for-each-ref", "refs/agent-terminal/2/"]);
            assert!(!listed.contains("pre-restore-"), "{listed}");
        }

        #[test]
        fn a_skipped_file_with_an_undecodable_name_refuses_the_undo() {
            use std::os::unix::ffi::OsStrExt;
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            let head = sh(dir, &["rev-parse", "HEAD"]);
            fs::write(dir.join("keep.txt"), "v2\n").unwrap();
            let odd = dir.join(std::ffi::OsStr::from_bytes(b"odd\xff.key"));
            fs::write(&odd, "k\n").unwrap();
            let err = prepare(&repo, 6, &head).unwrap_err();
            assert!(err.contains("not valid UTF-8"), "{err}");
            let listed = sh(dir, &["for-each-ref", "refs/agent-terminal/6/"]);
            assert!(
                !listed.contains("pre-restore-"),
                "pin left behind: {listed}"
            );
            assert_eq!(fs::read_to_string(&odd).unwrap(), "k\n");
        }

        #[test]
        fn a_file_the_pin_skipped_is_never_overwritten() {
            use crate::git::{take_checkpoint, CheckpointOutcome, MAX_UNTRACKED_BYTES};
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            fs::write(dir.join("data.bin"), "small\n").unwrap();
            let CheckpointOutcome::Created(cp, _) = take_checkpoint(&repo, 8, "t").unwrap() else {
                panic!("expected a checkpoint");
            };
            let big = vec![b'x'; (MAX_UNTRACKED_BYTES + 1) as usize];
            fs::write(dir.join("data.bin"), &big).unwrap();
            fs::write(dir.join("keep.txt"), "later\n").unwrap();

            let plan = prepare(&repo, 8, &cp.commit).unwrap();
            assert_eq!(plan.protected, vec!["data.bin".to_string()]);
            assert!(!plan.changed.contains(&"data.bin".to_string()));
            assert!(plan.changed.contains(&"keep.txt".to_string()));

            let done = apply(&repo, &plan).unwrap();
            assert!(done.mismatched.is_empty(), "{:?}", done.mismatched);
            let kept = fs::read(dir.join("data.bin")).unwrap();
            assert_eq!(kept.len(), big.len(), "the skipped file was overwritten");
            assert!(kept == big, "the skipped file was overwritten");
            assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "v1\n");
        }

        #[test]
        fn a_directory_where_the_target_has_none_is_left_alone() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            let repo = discover(dir).unwrap().unwrap();
            let head = sh(dir, &["rev-parse", "HEAD"]);
            let nested = dir.join("vendor/lib");
            fs::create_dir_all(&nested).unwrap();
            sh(&nested, &["init", "-q"]);
            fs::write(nested.join("x.txt"), "x\n").unwrap();
            let plan = prepare(&repo, 1, &head).unwrap();
            apply(&repo, &plan).unwrap();
            assert!(nested.join("x.txt").exists());
        }
    }
}
