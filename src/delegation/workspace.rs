use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use agent_core::delegation::authority::WorkspaceScope;
use agent_core::delegation::{ErrorCode, ToolError, WorkerId};
use agent_kit::git::{git_raw, QUERY_TIMEOUT_SECS};
use agent_kit::merge_queue::OwnWorktree;
use agent_kit::worktree;

/// What `plan_lease` resolved at acceptance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeasePlan {
    pub source_repo: PathBuf,
    pub base_commit: String,
    pub branch: String,
    pub path: PathBuf,
    pub dirty_parent: bool,
}

/// A created worktree, canonical and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeLease {
    pub source_repo: PathBuf,
    pub worktree: PathBuf,
    pub admin: Option<PathBuf>,
    pub branch: String,
    pub base_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cleanup {
    Removed,
    Retained(String),
}

fn unsupported(message: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::UnsupportedWorkspace, message)
}

fn untrusted(message: impl Into<String>) -> ToolError {
    ToolError::new(ErrorCode::WorkspaceUntrusted, message)
}

/// Returns the branch a worker's lease is on.
fn lease_branch(worker: &WorkerId) -> String {
    worktree::worker_branch(worker.as_str())
}

/// Returns whether `path` reaches no symlink.
fn no_symlink_component(path: &Path) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let existing = path
        .ancestors()
        .find(|a| std::fs::symlink_metadata(a).is_ok());
    match existing {
        Some(a) => std::fs::canonicalize(a).is_ok_and(|real| real == a),
        None => false,
    }
}

/// Returns whether a worktree path falls where the sensitive-file list applies.
fn sensitive_location(path: &Path) -> bool {
    crate::tool_policy::sensitive_anywhere(path, None)
}

/// Checks the worktree's physical location against the source tree.
fn check_location(source: &Path, path: &Path) -> Result<(), ToolError> {
    if !no_symlink_component(path) {
        return Err(untrusted("the worktree path goes through a symlink"));
    }
    if path.starts_with(source) || source.starts_with(path) {
        return Err(untrusted(
            "the worktree path overlaps the source repository",
        ));
    }
    if sensitive_location(path) {
        return Err(untrusted("the worktree path is in a sensitive location"));
    }
    Ok(())
}

/// Returns whether `tree` has uncommitted or untracked changes.
fn has_changes(tree: &Path) -> bool {
    git_raw(
        tree,
        ["status", "--porcelain", "--untracked-files=normal"],
        &[],
        QUERY_TIMEOUT_SECS,
    )
    .map_or(true, |out| !out.is_empty())
}

fn head_of(tree: &Path) -> Result<String, String> {
    git_raw(
        tree,
        ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        &[],
        QUERY_TIMEOUT_SECS,
    )
    .map(|out| String::from_utf8_lossy(&out).trim().to_owned())
}

/// Plans a lease from the source repository, base commit, branch and path.
pub(crate) fn plan_lease(
    caller_tree: &Path,
    base: &str,
    worker: &WorkerId,
    root: Option<&Path>,
) -> Result<LeasePlan, ToolError> {
    let caller = resolved(caller_tree)?;
    let plan = plan_from(&caller, base, worker, root)?;
    Ok(LeasePlan {
        dirty_parent: has_changes(&caller),
        ..plan
    })
}

/// Plans the lease of an agent that resolves a merge, without looking at the files of the caller.
pub(crate) fn plan_merge_lease(
    caller_tree: &Path,
    base: &str,
    worker: &WorkerId,
) -> Result<LeasePlan, ToolError> {
    plan_from(&resolved(caller_tree)?, base, worker, None)
}

fn resolved(caller_tree: &Path) -> Result<PathBuf, ToolError> {
    std::fs::canonicalize(caller_tree)
        .map_err(|e| unsupported(format!("cannot resolve the caller's directory: {e}")))
}

/// Plans a lease from the repository that `caller` is in.
fn plan_from(
    caller: &Path,
    base: &str,
    worker: &WorkerId,
    root: Option<&Path>,
) -> Result<LeasePlan, ToolError> {
    let main = worktree::main_toplevel(caller).map_err(unsupported)?;
    let source_repo = std::fs::canonicalize(&main)
        .map_err(|e| unsupported(format!("cannot resolve the repository: {e}")))?;
    let base_commit = worktree::resolve_base(caller, base)
        .map_err(|e| ToolError::invalid("base", "not_a_commit").with_detail("reason", e))?;
    let branch = lease_branch(worker);
    worktree::check_new_branch(&source_repo, &branch).map_err(unsupported)?;
    let path = worktree::default_path(&source_repo, &branch, root);
    check_location(&source_repo, &path)?;
    Ok(LeasePlan {
        dirty_parent: false,
        source_repo,
        base_commit,
        branch,
        path,
    })
}

/// Creates the planned worktree and proves it.
pub(crate) fn create_lease(plan: &LeasePlan) -> Result<WorktreeLease, ToolError> {
    create_lease_by(plan, |plan| {
        worktree::add(
            &plan.source_repo,
            &plan.branch,
            &plan.path,
            &plan.base_commit,
        )
    })
}

/// Creates the planned worktree without running a program of the repository, and proves it.
pub(crate) fn create_merge_lease(plan: &LeasePlan) -> Result<WorktreeLease, ToolError> {
    create_lease_by(plan, |plan| {
        OwnWorktree {
            main: plan.source_repo.clone(),
            path: plan.path.clone(),
            branch: plan.branch.clone(),
            commit: plan.base_commit.clone(),
        }
        .make()
    })
}

/// Makes the planned worktree with `make` and proves it.
fn create_lease_by(
    plan: &LeasePlan,
    make: impl FnOnce(&LeasePlan) -> Result<(), String>,
) -> Result<WorktreeLease, ToolError> {
    check_location(&plan.source_repo, &plan.path)?;
    make(plan).map_err(unsupported)?;
    let mut lease = WorktreeLease {
        source_repo: plan.source_repo.clone(),
        worktree: plan.path.clone(),
        admin: None,
        branch: plan.branch.clone(),
        base_commit: plan.base_commit.clone(),
    };
    let proven = admin_of(&lease)
        .and_then(|admin| {
            lease.admin = Some(admin);
            verify_lease(&lease)
        })
        .and_then(|()| match head_of(&lease.worktree) {
            Ok(head) if head == plan.base_commit => Ok(()),
            Ok(_) => Err(untrusted("the new worktree is not at the base commit")),
            Err(e) => Err(untrusted(e)),
        });
    if let Err(e) = proven {
        tracing::warn!(
            reason = %e.message,
            path = %lease.worktree.display(),
            "a new worktree failed its checks and was kept"
        );
        return Err(e
            .with_detail(
                "retained_worktree",
                lease.worktree.to_string_lossy().into_owned(),
            )
            .with_detail("branch", lease.branch.clone()));
    }
    Ok(lease)
}

/// Returns git's own folder for a lease's worktree: the recorded one, else the one the repository lists.
pub(crate) fn admin_of(lease: &WorktreeLease) -> Result<PathBuf, ToolError> {
    match &lease.admin {
        Some(admin) => Ok(admin.clone()),
        None => worktree::listed_admin(&lease.source_repo, &lease.worktree).map_err(untrusted),
    }
}

/// Verifies a lease's worktree before an agent starts in it; a merge's agent needs its own branch.
pub(crate) fn verify_launch(lease: &WorktreeLease, for_merge: bool) -> Result<(), ToolError> {
    if for_merge {
        return verify_lease(lease);
    }
    verify_place(lease)?;
    verify_head(lease)
}

/// Refuses a worktree that is on, rebasing or bisecting a branch another worker or another worktree has.
fn verify_head(lease: &WorktreeLease) -> Result<(), ToolError> {
    let admin = admin_of(lease)?;
    let head = worktree::head_ref(&lease.worktree).map_err(untrusted)?;
    let mut held = worktree::reserved_by(&admin).map_err(untrusted)?;
    held.extend(head.clone());
    for full in held {
        let Some(branch) = full.strip_prefix("refs/heads/") else {
            return Err(untrusted("the worktree's HEAD is not on a branch"));
        };
        if branch == lease.branch {
            continue;
        }
        if worktree::is_worker_branch(branch) {
            return Err(untrusted("the worktree is on another worker's branch"));
        }
        let own = usize::from(head.as_ref() == Some(&full));
        let checkouts = worktree::checkouts_of(&lease.source_repo, &full).map_err(untrusted)?;
        let reserved = worktree::is_reserved_elsewhere(&lease.source_repo, &admin, &full)
            .map_err(untrusted)?;
        if checkouts > own || reserved {
            return Err(untrusted(
                "the worktree's branch is in use in another worktree too",
            ));
        }
    }
    Ok(())
}

/// Verifies that a lease's worktree is the one it names and still on the lease's own branch.
pub(crate) fn verify_lease(lease: &WorktreeLease) -> Result<(), ToolError> {
    verify_place(lease)?;
    if worktree::current_branch(&lease.worktree).as_deref() != Some(lease.branch.as_str()) {
        return Err(untrusted("the worktree is no longer on its branch"));
    }
    Ok(())
}

/// Verifies that a lease's worktree is the one it names, whatever it has checked out.
pub(crate) fn verify_place(lease: &WorktreeLease) -> Result<(), ToolError> {
    let meta = std::fs::symlink_metadata(&lease.worktree)
        .map_err(|e| untrusted(format!("the worktree is gone: {e}")))?;
    if !meta.is_dir() {
        return Err(untrusted("the worktree is not a directory"));
    }
    let real = std::fs::canonicalize(&lease.worktree)
        .map_err(|e| untrusted(format!("cannot resolve the worktree: {e}")))?;
    if real != lease.worktree {
        return Err(untrusted("the worktree path goes through a symlink"));
    }
    check_location(&lease.source_repo, &lease.worktree)?;
    let dot_git = std::fs::symlink_metadata(lease.worktree.join(".git"))
        .map_err(|e| untrusted(format!("the worktree has no .git: {e}")))?;
    if !dot_git.is_file() {
        return Err(untrusted("the worktree's .git is not a plain file"));
    }
    let main = worktree::main_toplevel(&lease.worktree).map_err(untrusted)?;
    let main = std::fs::canonicalize(main).map_err(|e| untrusted(e.to_string()))?;
    if main != lease.source_repo {
        return Err(untrusted("the worktree belongs to another repository"));
    }
    let admin = admin_of(lease)?;
    if !worktree::is_linked_by(&lease.source_repo, &lease.worktree, &admin) {
        return Err(untrusted(
            "the worktree's .git does not lead to its own git folder",
        ));
    }
    Ok(())
}

/// Removes the worktree after close only when it is clean and no tab is in it.
pub(crate) fn cleanup_if_clean(
    lease: &WorktreeLease,
    tab_open_in: bool,
) -> Result<Cleanup, String> {
    cleanup_by(
        lease,
        tab_open_in,
        || worktree::is_clean(&lease.worktree),
        || worktree::remove(&lease.source_repo, &lease.worktree),
    )
}

/// Removes the worktree of a merge's agent as [`cleanup_if_clean`] does, without running a program of the repository.
pub(crate) fn cleanup_merge_lease(
    lease: &WorktreeLease,
    tab_open_in: bool,
) -> Result<Cleanup, String> {
    let own = OwnWorktree {
        main: lease.source_repo.clone(),
        path: lease.worktree.clone(),
        branch: lease.branch.clone(),
        commit: lease.base_commit.clone(),
    };
    cleanup_by(lease, tab_open_in, || own.is_untouched(), || own.remove())
}

/// Removes a worktree with `remove` when it is the lease's still, no tab is in it and `is_clean` holds.
fn cleanup_by(
    lease: &WorktreeLease,
    tab_open_in: bool,
    is_clean: impl FnOnce() -> Result<bool, String>,
    remove: impl FnOnce() -> Result<(), String>,
) -> Result<Cleanup, String> {
    if tab_open_in {
        return Ok(Cleanup::Retained("a tab is open in it".to_owned()));
    }
    if lease.branch.starts_with('-') || lease.worktree.as_os_str() == OsStr::new("") {
        return Ok(Cleanup::Retained("the lease is malformed".to_owned()));
    }
    if let Err(e) = verify_lease(lease) {
        return Ok(Cleanup::Retained(e.message));
    }
    match is_clean() {
        Ok(true) => {}
        Ok(false) => {
            return Ok(Cleanup::Retained(
                "it has changes, untracked or ignored files".to_owned(),
            ))
        }
        Err(e) => return Ok(Cleanup::Retained(e)),
    }
    remove()?;
    Ok(Cleanup::Removed)
}

/// Returns the authority scope a lease grants.
pub(crate) fn scope(lease: &WorktreeLease) -> WorkspaceScope {
    WorkspaceScope::Lease {
        source_repo: lease.source_repo.to_string_lossy().into_owned(),
        worktree: lease.worktree.to_string_lossy().into_owned(),
        base_commit: lease.base_commit.clone(),
        allowed_relative: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_kit::test_support::git;
    use std::fs;

    /// Makes a temporary repository with two commits, or `None` without git.
    fn new_repo() -> Option<(tempfile::TempDir, PathBuf)> {
        if !agent_kit::git::git_installed() {
            return None;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let main = tmp
            .path()
            .canonicalize()
            .expect("canonical")
            .join("work/main");
        fs::create_dir_all(&main).expect("mkdir");
        git(&main, &["init", "-q"]);
        fs::write(main.join("a.txt"), "a\n").expect("write");
        fs::write(main.join(".gitignore"), "build/\n").expect("write");
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "one"]);
        fs::write(main.join("a.txt"), "a2\n").expect("write");
        git(&main, &["commit", "-q", "-am", "two"]);
        Some((tmp, main))
    }

    fn worker() -> WorkerId {
        WorkerId::parse("w_lease001").expect("id")
    }

    #[test]
    fn a_lease_is_created_at_the_base_and_leaves_the_user_state_alone() {
        let Some((_tmp, main)) = new_repo() else {
            return;
        };
        let first = git(&main, &["rev-parse", "HEAD~1"]);
        let head_before = git(&main, &["rev-parse", "HEAD"]);
        fs::write(main.join("a.txt"), "user edit\n").expect("write");
        fs::write(main.join("new.txt"), "staged\n").expect("write");
        git(&main, &["add", "new.txt"]);
        let index_before = git(&main, &["diff", "--cached", "--name-status"]);
        let status_before = git(&main, &["status", "--porcelain"]);

        let plan = plan_lease(&main, "HEAD~1", &worker(), None).expect("plan");
        assert_eq!(plan.source_repo, main);
        assert_eq!(plan.base_commit, first);
        assert_eq!(plan.branch, "agent-terminal/w_lease001");
        assert!(plan.dirty_parent, "uncommitted work is warned about");
        assert!(!plan.path.starts_with(&main));

        let lease = create_lease(&plan).expect("lease");
        assert_eq!(lease.worktree, plan.path);
        assert_eq!(git(&lease.worktree, &["rev-parse", "HEAD"]), first);
        assert_eq!(
            fs::read_to_string(lease.worktree.join("a.txt"))
                .ok()
                .as_deref(),
            Some("a\n")
        );
        assert_eq!(verify_lease(&lease), Ok(()));
        assert!(matches!(
            scope(&lease),
            WorkspaceScope::Lease { ref worktree, ref base_commit, .. }
                if Path::new(worktree) == lease.worktree && *base_commit == first
        ));

        assert_eq!(git(&main, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(git(&main, &["symbolic-ref", "HEAD"]), "refs/heads/main");
        assert_eq!(
            git(&main, &["diff", "--cached", "--name-status"]),
            index_before
        );
        assert_eq!(git(&main, &["status", "--porcelain"]), status_before);

        assert!(plan_lease(&main, "HEAD", &worker(), None).is_err());
    }

    #[test]
    fn a_clean_parent_has_no_warning_and_a_bad_base_is_refused() {
        let Some((_tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "main", &worker(), None).expect("plan");
        assert!(!plan.dirty_parent);
        for bad in ["nope", "--all", "-x", ""] {
            let err = plan_lease(&main, bad, &worker(), None).expect_err(bad);
            assert_eq!(err.code, ErrorCode::InvalidArgument, "{bad}");
        }
    }

    #[test]
    fn cleanup_keeps_a_dirty_worktree_and_always_the_branch() {
        let Some((_tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let lease = create_lease(&plan).expect("lease");

        fs::write(lease.worktree.join("work.txt"), "child work\n").expect("write");
        assert!(matches!(
            cleanup_if_clean(&lease, false),
            Ok(Cleanup::Retained(_))
        ));
        assert!(lease.worktree.join("work.txt").exists());
        fs::remove_file(lease.worktree.join("work.txt")).expect("rm");

        fs::create_dir_all(lease.worktree.join("build")).expect("mkdir");
        fs::write(lease.worktree.join("build/out"), "x").expect("write");
        assert!(matches!(
            cleanup_if_clean(&lease, false),
            Ok(Cleanup::Retained(_))
        ));
        fs::remove_dir_all(lease.worktree.join("build")).expect("rm");

        assert_eq!(
            cleanup_if_clean(&lease, true),
            Ok(Cleanup::Retained("a tab is open in it".to_owned()))
        );
        assert!(lease.worktree.exists());

        assert_eq!(cleanup_if_clean(&lease, false), Ok(Cleanup::Removed));
        assert!(!lease.worktree.exists());
        assert_eq!(
            git(
                &main,
                &[
                    "rev-parse",
                    "--verify",
                    "refs/heads/agent-terminal/w_lease001"
                ]
            ),
            plan.base_commit
        );
    }

    #[test]
    fn a_symlinked_or_nested_location_is_refused() {
        let Some((tmp, main)) = new_repo() else {
            return;
        };
        let real = tmp
            .path()
            .canonicalize()
            .expect("canonical")
            .join("real-root");
        fs::create_dir_all(&real).expect("mkdir");
        let link = tmp
            .path()
            .canonicalize()
            .expect("canonical")
            .join("link-root");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let err = plan_lease(&main, "HEAD", &worker(), Some(&link)).expect_err("symlink");
        assert_eq!(err.code, ErrorCode::WorkspaceUntrusted);
        let err = plan_lease(&main, "HEAD", &worker(), Some(&main)).expect_err("nested");
        assert_eq!(err.code, ErrorCode::WorkspaceUntrusted);
        let sensitive = main.parent().expect("parent").join(".claude");
        let err = plan_lease(&main, "HEAD", &worker(), Some(&sensitive)).expect_err("sensitive");
        assert_eq!(err.code, ErrorCode::WorkspaceUntrusted);
        let plan = plan_lease(&main, "HEAD", &worker(), Some(&real)).expect("plan");
        assert!(plan.path.starts_with(&real));
    }

    #[test]
    fn an_unproven_worktree_is_kept_with_its_ignored_output() {
        use std::os::unix::fs::PermissionsExt;
        let Some((tmp, main)) = new_repo() else {
            return;
        };
        let hooks = tmp.path().canonicalize().expect("canonical").join("hooks");
        fs::create_dir_all(&hooks).expect("mkdir");
        let hook = hooks.join("post-checkout");
        fs::write(
            &hook,
            "#!/bin/sh\nmkdir -p build\necho made > build/out\ngit symbolic-ref HEAD refs/heads/elsewhere\n",
        )
        .expect("write");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod");
        git(
            &main,
            &["config", "core.hooksPath", hooks.to_str().expect("utf8")],
        );

        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let err = create_lease(&plan).expect_err("the proof fails");
        assert_eq!(err.code, ErrorCode::WorkspaceUntrusted);
        let details = err.details.expect("details");
        assert_eq!(
            details.get("retained_worktree").and_then(|v| v.as_str()),
            plan.path.to_str()
        );
        assert!(plan.path.is_dir());
        assert_eq!(
            fs::read_to_string(plan.path.join("build/out"))
                .ok()
                .as_deref(),
            Some("made\n")
        );
    }

    #[test]
    fn a_worktree_off_its_branch_keeps_its_place_and_is_never_cleaned_up() {
        let Some((_tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let lease = create_lease(&plan).expect("lease");
        for away in [&["-b", "other"][..], &["--detach"][..]] {
            git(
                &lease.worktree,
                &[&["checkout", "-q"][..], away, &[lease.branch.as_str()][..]].concat(),
            );
            git(
                &lease.worktree,
                &["commit", "-q", "--allow-empty", "-m", "work"],
            );
            assert_eq!(verify_place(&lease), Ok(()), "{away:?}");
            assert!(verify_lease(&lease).is_err(), "{away:?}");
            assert!(
                matches!(cleanup_if_clean(&lease, false), Ok(Cleanup::Retained(_))),
                "{away:?}"
            );
            assert!(lease.worktree.exists(), "{away:?}");
            let own = format!("refs/heads/{}", lease.branch);
            assert_eq!(git(&main, &["rev-parse", &own]), plan.base_commit);
        }
        let Some((_other_tmp, other)) = new_repo() else {
            return;
        };
        let foreign = WorktreeLease {
            source_repo: other,
            ..lease
        };
        assert!(verify_place(&foreign).is_err(), "another repository");
    }

    /// Makes a second worker's lease of the same repository.
    fn second_lease(main: &Path) -> WorktreeLease {
        let id = WorkerId::parse("w_lease002").expect("id");
        let plan = plan_lease(main, "HEAD", &id, None).expect("plan");
        create_lease(&plan).expect("lease")
    }

    #[test]
    fn a_worktree_that_leads_to_other_git_folders_is_refused() {
        let Some((_tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let lease = create_lease(&plan).expect("lease");
        let peer = second_lease(&main);
        let unrecorded = WorktreeLease {
            admin: None,
            ..lease.clone()
        };
        let own = lease.admin.clone().expect("recorded");
        let other = peer.admin.clone().expect("recorded");
        assert_ne!(own, other);
        assert_eq!(admin_of(&unrecorded), Ok(own.clone()));
        let link = lease.worktree.join(".git");
        let back = other.join("gitdir");
        let (link_was, back_was) = (
            fs::read(&link).expect("link"),
            fs::read(&back).expect("back"),
        );
        let both = |ok: bool, what: &str| {
            assert_eq!(verify_place(&lease).is_ok(), ok, "recorded: {what}");
            assert_eq!(verify_place(&unrecorded).is_ok(), ok, "derived: {what}");
        };
        both(true, "as made");
        for to in [&other, &main.join(".git")] {
            fs::write(&link, format!("gitdir: {}\n", to.display())).expect("write");
            both(false, "the link alone");
        }
        fs::write(&link, format!("gitdir: {}\n", other.display())).expect("write");
        fs::write(&back, format!("{}\n", link.display())).expect("write");
        both(false, "the peer's folder leads back too");
        fs::write(&link, link_was).expect("write");
        both_recorded_only(&lease, &unrecorded);
        fs::write(&back, back_was).expect("write");
        both(true, "put back");
    }

    /// Checks that two git folders claiming one worktree are told apart only by the record.
    fn both_recorded_only(lease: &WorktreeLease, unrecorded: &WorktreeLease) {
        assert_eq!(verify_place(lease), Ok(()));
        assert!(verify_place(unrecorded).is_err(), "it cannot tell which");
    }

    #[test]
    fn a_branch_that_someone_else_has_refuses_a_launch() {
        let Some((tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let lease = create_lease(&plan).expect("lease");
        let peer = second_lease(&main);
        let ok = || verify_launch(&lease, false).is_ok();
        let go = |to: &[&str]| {
            let args = [&["checkout", "-q", "--ignore-other-worktrees"][..], to].concat();
            git(&lease.worktree, &args);
        };
        assert!(ok());
        go(&["-b", "free"]);
        assert!(ok(), "an ordinary branch");
        assert!(verify_launch(&lease, true).is_err(), "not for a merge");
        go(&["--detach"]);
        assert!(ok(), "a detached commit");
        go(&[&peer.branch]);
        assert!(!ok(), "another worker's");
        git(&peer.worktree, &["checkout", "-q", "--detach"]);
        assert!(!ok(), "another worker's, though it is not on it");
        git(
            &lease.worktree,
            &[
                "symbolic-ref",
                "refs/heads/alias",
                &format!("refs/heads/{}", peer.branch),
            ],
        );
        go(&["--detach"]);
        git(
            &lease.worktree,
            &["symbolic-ref", "HEAD", "refs/heads/alias"],
        );
        assert!(!ok(), "another worker's, by another name");
        let main_branch = git(&main, &["symbolic-ref", "--short", "HEAD"]);
        go(&[&main_branch]);
        assert!(!ok(), "the main folder's");
        go(&["free"]);
        assert!(ok());
        let user = tmp.path().join("user");
        let user = user.to_str().expect("path");
        git(&main, &["worktree", "add", "-q", "-f", user, "free"]);
        assert!(!ok(), "one a worktree of the user has");
        go(&[&lease.branch]);
        assert!(ok(), "its own");
    }

    /// Stops a rebase of the branch checked out in `dir` at its first step.
    fn pause_rebase(dir: &Path) {
        git(dir, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(
            dir,
            &[
                "-c",
                "sequence.editor=sed -i 1ibreak",
                "rebase",
                "-q",
                "-i",
                "HEAD~1",
            ],
        );
    }

    #[test]
    fn a_branch_being_rebased_or_bisected_elsewhere_refuses_a_launch() {
        let Some((tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let lease = create_lease(&plan).expect("lease");
        let user = tmp.path().join("user");
        let at = user.to_str().expect("path");
        git(&main, &["worktree", "add", "-q", "-b", "topic", at]);
        let ok = || verify_launch(&lease, false).is_ok();
        let take = |branch: &str| {
            let args = ["checkout", "-q", "--ignore-other-worktrees", branch];
            git(&lease.worktree, &args);
        };
        pause_rebase(&user);
        take("topic");
        assert_eq!(
            worktree::checkouts_of(&main, "refs/heads/topic"),
            Ok(1),
            "git lists the other as detached"
        );
        assert!(!ok(), "a paused rebase");
        git(&user, &["rebase", "--abort"]);
        git(&user, &["checkout", "-q", "--detach"]);
        assert!(ok(), "nobody else has it now");
        git(
            &user,
            &["checkout", "-q", "--ignore-other-worktrees", "topic"],
        );
        git(&user, &["bisect", "start"]);
        git(&user, &["checkout", "-q", "--detach"]);
        assert!(!ok(), "a bisect");
        git(&user, &["checkout", "-q", "-b", "spare"]);
        git(&user, &["bisect", "reset", "HEAD"]);
        assert!(ok());
        let theirs = worktree::listed_admin(&main, &user).expect("listed");
        for (file, held) in [
            ("rebase-apply/head-name", "refs/heads/topic\n"),
            ("rebase-merge/update-refs", "refs/heads/topic\naaa\nbbb\n"),
        ] {
            let file = theirs.join(file);
            let dir = file.parent().expect("dir");
            fs::create_dir(dir).expect("dir");
            fs::write(&file, held).expect("write");
            assert!(!ok(), "{}", file.display());
            fs::write(&file, "refs/heads/spare\n").expect("write");
            assert!(ok(), "another branch in {}", file.display());
            fs::remove_file(&file).expect("remove");
            fs::create_dir(&file).expect("dir");
            assert!(!ok(), "unreadable {}", file.display());
            fs::remove_dir_all(dir).expect("remove");
        }
        assert!(ok());
    }

    #[test]
    fn a_paused_rebase_in_the_worktree_itself_counts_as_being_on_its_branch() {
        let Some((_tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let lease = create_lease(&plan).expect("lease");
        pause_rebase(&lease.worktree);
        assert_eq!(verify_launch(&lease, false), Ok(()), "its own branch");
        git(&lease.worktree, &["rebase", "--abort"]);
        git(&lease.worktree, &["checkout", "-q", "-b", "free"]);
        pause_rebase(&lease.worktree);
        assert_eq!(verify_launch(&lease, false), Ok(()), "an ordinary branch");
        git(&lease.worktree, &["rebase", "--abort"]);
        let main_branch = git(&main, &["symbolic-ref", "--short", "HEAD"]);
        let args = ["checkout", "-q", "--ignore-other-worktrees", &main_branch];
        git(&lease.worktree, &args);
        pause_rebase(&lease.worktree);
        assert!(verify_launch(&lease, false).is_err(), "the main folder's");
    }

    #[test]
    fn verify_notices_a_moved_or_replaced_worktree() {
        let Some((tmp, main)) = new_repo() else {
            return;
        };
        let plan = plan_lease(&main, "HEAD", &worker(), None).expect("plan");
        let lease = create_lease(&plan).expect("lease");
        git(&lease.worktree, &["checkout", "-q", "-b", "other"]);
        assert!(verify_lease(&lease).is_err());
        git(
            &lease.worktree,
            &["checkout", "-q", "agent-terminal/w_lease001"],
        );
        assert_eq!(verify_lease(&lease), Ok(()));
        let link = tmp
            .path()
            .canonicalize()
            .expect("canonical")
            .join("wt-link");
        std::os::unix::fs::symlink(&lease.worktree, &link).expect("symlink");
        let linked = WorktreeLease {
            worktree: link,
            ..lease.clone()
        };
        assert!(verify_lease(&linked).is_err());
        assert!(verify_place(&linked).is_err());
        assert!(matches!(
            cleanup_if_clean(&linked, false),
            Ok(Cleanup::Retained(_))
        ));
        assert!(lease.worktree.exists());
    }
}
