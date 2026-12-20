//! Git plumbing for turn checkpoints: repo discovery, working-tree snapshots,
//! and the hidden refs that record them.
//!
//! A snapshot is written through a private index file, never the user's, so
//! taking one leaves the index, HEAD, the working tree and the stash exactly as
//! they were. Checkpoints live under [`REF_ROOT`], which a default `git push`
//! does not send.
//!
//! Everything here shells out to `git` and blocks: call it off the main thread.
//! The parsers and filters are pure and unit-tested on their own.

use crate::exec::{run_command, run_command_capped};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tracing::{debug, info, warn};

mod fork;
mod worktree_base;
pub use fork::{
    drop_fork_baseline, fork_changes, fork_ref, is_fork_ref, keep_fork_baseline,
    lay_in_fork_worktree, take_fork_baseline, BaselineOutcome, ForkBaseline, ForkChanges, LaidIn,
    FORK_REF_ROOT,
};
pub use worktree_base::{take_worktree_baseline, worktree_diff, worktree_stat};

/// Timeout for read-only queries.
pub const QUERY_TIMEOUT_SECS: u64 = 5;
/// Timeout for each step of a snapshot. `add -u` hashes every changed file.
pub const SNAPSHOT_TIMEOUT_SECS: u64 = 10;
/// Namespace for checkpoint refs: `refs/agent-terminal/<tab key>/<seq>`.
pub const REF_ROOT: &str = "refs/agent-terminal";
/// Untracked files larger than this are left out of a snapshot, so a stray
/// build artefact that is not gitignored cannot bloat `.git/objects`.
pub const MAX_UNTRACKED_BYTES: u64 = 5 * 1024 * 1024;
/// At most this many untracked files are captured per snapshot.
pub const MAX_UNTRACKED_FILES: usize = 2_000;
/// Checkpoints kept per tab; the oldest go first.
pub const MAX_CHECKPOINTS_PER_TAB: usize = 50;
/// Checkpoints older than this are deleted, whichever tab made them.
///
/// Ceiling: a tab open for longer than this loses its own oldest checkpoints,
/// and with them the "since this tab opened" base. Upgrade path: record live
/// tab keys somewhere shared and spare them.
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const AUTHOR_NAME: &str = "agent-terminal";
const AUTHOR_EMAIL: &str = "agent-terminal@localhost";
/// Up to 2,000 short paths per `update-index` call; a 64 KiB byte bound
/// (including terminators and argv pointers) keeps long paths inside ARG_MAX.
const UPDATE_INDEX_BATCH: usize = 2_000;
const UPDATE_INDEX_BYTES: usize = 64 * 1024;
/// Skipped paths listed in a checkpoint's commit message.
const MAX_SKIPPED_IN_MESSAGE: usize = 50;

/// Inherited variables that would point git at some other repository or
/// index than the directory it is run in. A terminal launched from inside a
/// git hook, for one, would carry them.
const REDIRECTING_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_NAMESPACE",
];

/// Settings that make the private index a plain, self-contained file.
///
/// A split index would have git write shared-index files into the repository
/// for it, and an fsmonitor or untracked cache would record tokens meant for
/// the user's own index. Reading the real index (which may be split) still
/// works with these off.
const SNAPSHOT_CONFIG: &[&str] = &[
    "-c",
    "core.splitIndex=false",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];

fn command<I, S>(dir: &Path, args: I, env: &[(&str, &OsStr)]) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(dir);
    for var in REDIRECTING_VARS {
        cmd.env_remove(var);
    }
    // No credential prompts, no optional index locks (so a refresh never
    // races the agent's own git commands for index.lock), and stable
    // messages to match on.
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C");
    for (name, value) in env {
        cmd.env(name, value);
    }
    #[cfg(test)]
    GIT_CALLS.with(|n| n.set(n.get() + 1));
    cmd
}

#[cfg(test)]
thread_local! {
    /// How many git processes this thread has started (tests bound what a step costs).
    pub(crate) static GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`git_raw`] with `input` on git's stdin (`--index-info`, `--stdin` and the like).
pub fn git_raw_with_input<I, S>(
    dir: &Path,
    args: I,
    env: &[(&str, &OsStr)],
    timeout_secs: u64,
    input: Vec<u8>,
) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output =
        crate::exec::run_command_with_input(command(dir, args, env), "git", timeout_secs, input)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failure_message(&output.stderr))
    }
}

/// Runs git in `dir` and returns its output whatever the exit status.
pub fn git_output<I, S>(
    dir: &Path,
    args: I,
    env: &[(&str, &OsStr)],
    timeout_secs: u64,
) -> Result<std::process::Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_command(command(dir, args, env), "git", timeout_secs)
}

/// [`git_output`] in a process group of its own, killed whole on timeout, for a git that runs
/// the user's hooks or signing helpers (`git commit`).
pub fn git_output_in_group<I, S>(
    dir: &Path,
    args: I,
    env: &[(&str, &OsStr)],
    timeout_secs: u64,
) -> Result<std::process::Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    crate::exec::run_command_in_group(command(dir, args, env), "git", timeout_secs)
}

/// Runs git in `dir` and returns its raw stdout. A non-zero exit is an `Err`
/// carrying git's own message.
pub fn git_raw<I, S>(
    dir: &Path,
    args: I,
    env: &[(&str, &OsStr)],
    timeout_secs: u64,
) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = git_output(dir, args, env, timeout_secs)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failure_message(&output.stderr))
    }
}

pub(crate) fn failure_message(stderr: &[u8]) -> String {
    let message = String::from_utf8_lossy(stderr).trim().to_string();
    if message.is_empty() {
        "git failed without saying why".to_string()
    } else {
        message
    }
}

fn trimmed(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// Whether a `git` binary can be run at all. Checked once per process: without
/// git, every tab is simply "not a repository" rather than an error.
pub fn git_installed() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(|| {
        let mut cmd = Command::new("git");
        cmd.arg("--version");
        let found = run_command(cmd, "git", QUERY_TIMEOUT_SECS).is_ok_and(|o| o.status.success());
        if !found {
            info!("git is not available; checkpoints and diffs are off");
        }
        found
    })
}

/// A repository as seen from one directory inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// Root of the working tree (of this linked worktree, if it is one).
    pub toplevel: PathBuf,
    /// This worktree's git directory: `.git`, or `.git/worktrees/<name>`.
    pub git_dir: PathBuf,
    /// This worktree's real index file.
    pub index: PathBuf,
    /// `None` before the first commit.
    pub head: Option<String>,
    /// `None` on a detached HEAD.
    pub branch: Option<String>,
}

/// Parses `rev-parse --show-toplevel --absolute-git-dir --git-path index`,
/// run in `dir`. `--git-path` may answer relative to `dir`.
fn parse_rev_parse(stdout: &[u8], dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
    let mut lines = stdout
        .strip_suffix(b"\n")
        .unwrap_or(stdout)
        .split(|b| *b == b'\n')
        .map(|line| PathBuf::from(OsStr::from_bytes(line)));
    let toplevel = lines.next()?;
    let git_dir = lines.next()?;
    let index = lines.next()?;
    if lines.next().is_some()
        || [&toplevel, &git_dir, &index]
            .iter()
            .any(|p| p.as_os_str().is_empty())
    {
        return None;
    }
    let index = if index.is_absolute() {
        index
    } else {
        dir.join(index)
    };
    Some((toplevel, git_dir, index))
}

fn rev_parse_failure(stdout: &[u8]) -> String {
    let mut records = stdout
        .strip_suffix(b"\n")
        .unwrap_or(stdout)
        .split(|b| *b == b'\n');
    let mut count = 0;
    let empty = records.any(|record| {
        count += 1;
        record.is_empty()
    });
    if empty || count > 3 {
        "This repository's path contains a line break, which checkpoints do not support".to_string()
    } else {
        "git rev-parse gave an unexpected answer".to_string()
    }
}

/// Finds the repository `dir` belongs to. `Ok(None)` means it is not in one,
/// or git is not installed; `Err` means git ran and failed.
pub fn discover(dir: &Path) -> Result<Option<RepoInfo>, String> {
    if !git_installed() {
        return Ok(None);
    }
    let output = git_output(
        dir,
        [
            "rev-parse",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-path",
            "index",
        ],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    if !output.status.success() {
        let message = failure_message(&output.stderr);
        // Also covers being inside `.git` itself, where there is no work tree
        // to snapshot.
        if message.contains("not a git repository")
            || message.contains("must be run in a work tree")
        {
            return Ok(None);
        }
        return Err(message);
    }
    let (toplevel, git_dir, index) =
        parse_rev_parse(&output.stdout, dir).ok_or_else(|| rev_parse_failure(&output.stdout))?;

    let head = git_output(
        dir,
        ["rev-parse", "-q", "--verify", "HEAD^{commit}"],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    let head = head
        .status
        .success()
        .then(|| trimmed(&head.stdout))
        .filter(|s| !s.is_empty());
    let branch = git_output(
        dir,
        ["symbolic-ref", "-q", "--short", "HEAD"],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    let branch = branch
        .status
        .success()
        .then(|| trimmed(&branch.stdout))
        .filter(|s| !s.is_empty());

    Ok(Some(RepoInfo {
        toplevel,
        git_dir,
        index,
        head,
        branch,
    }))
}

/// Why an untracked path was left out of a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// Ignored now, though an older checkpoint may have captured it.
    IgnoredNow,
    /// A repository of its own; adding it would create a gitlink.
    NestedRepo,
    /// Its name marks it as likely to hold a secret.
    Secret,
    /// Larger than [`MAX_UNTRACKED_BYTES`]; carries the size.
    TooLarge(u64),
    /// Past [`MAX_UNTRACKED_FILES`].
    OverCount,
    /// Gone, or not a regular file or symlink, by the time it was checked.
    Unreadable,
}

/// An untracked path a snapshot did not capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: String,
    pub reason: SkipReason,
}

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let why = match &self.reason {
            SkipReason::IgnoredNow => "ignored now".to_string(),
            SkipReason::NestedRepo => "nested repository".to_string(),
            SkipReason::Secret => "may hold a secret".to_string(),
            SkipReason::TooLarge(bytes) => format!("{} KiB", bytes / 1024),
            SkipReason::OverCount => "over the file limit".to_string(),
            SkipReason::Unreadable => "unreadable".to_string(),
        };
        write!(f, "{} ({why})", self.path)
    }
}

/// Whether a path marks a file as likely to hold a secret, by its name or by a
/// directory it sits in. Deliberately broad: an `.env.example` left out of a
/// snapshot costs nothing, a real `.env` copied into `.git/objects` stays
/// there until gc. Not so broad as to match words inside ordinary source
/// names (`tokenizer.rs`, `secret_sharing.rs`), which would silently drop
/// code from every checkpoint.
pub fn is_secret_path(path: &Path) -> bool {
    const DIRS: &[&str] = &[
        ".ssh", ".aws", ".gnupg", ".kube", ".docker", ".azure", "gcloud",
    ];
    const NAMES: &[&str] = &[
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        ".htpasswd",
        "token",
        "tokens.json",
    ];
    const PREFIXES: &[&str] = &[
        ".env",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
        "credentials",
        "secrets.",
        "client_secret",
        "service-account",
        "service_account",
    ];
    const SUFFIXES: &[&str] = &[
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".p8",
        ".jks",
        ".keystore",
        ".kdbx",
        ".ovpn",
        ".gpg",
        ".asc",
        ".secret",
        ".token",
    ];
    let mut components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    let Some(name) = components.pop() else {
        return false;
    };
    components.iter().any(|dir| DIRS.contains(&dir.as_str()))
        || NAMES.contains(&name.as_str())
        || PREFIXES.iter().any(|p| name.starts_with(p))
        || SUFFIXES.iter().any(|s| name.ends_with(s))
        || name.contains(".tfstate")
}

/// Splits `ls-files -z --others` output into the paths to capture and the
/// ones to skip. `size_of` returns a path's size without following a final
/// symlink, or `None` when it is gone or not a regular file or symlink.
///
/// A nested repository is listed by git as one `dir/` entry — git does not
/// descend into it — so a trailing slash is what marks one.
pub fn filter_untracked(
    listing: &[u8],
    size_of: impl Fn(&Path) -> Option<u64>,
) -> (Vec<OsString>, Vec<Skipped>) {
    let mut kept = Vec::new();
    let mut skipped = Vec::new();
    for entry in listing.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let display = String::from_utf8_lossy(entry).to_string();
        let skip = |reason| Skipped {
            path: display.clone(),
            reason,
        };
        if entry.ends_with(b"/") {
            skipped.push(skip(SkipReason::NestedRepo));
            continue;
        }
        let path = Path::new(OsStr::from_bytes(entry));
        if is_secret_path(path) {
            skipped.push(skip(SkipReason::Secret));
            continue;
        }
        match size_of(path) {
            None => skipped.push(skip(SkipReason::Unreadable)),
            Some(size) if size > MAX_UNTRACKED_BYTES => {
                skipped.push(skip(SkipReason::TooLarge(size)))
            }
            Some(_) if kept.len() >= MAX_UNTRACKED_FILES => {
                skipped.push(skip(SkipReason::OverCount))
            }
            Some(_) => kept.push(path.as_os_str().to_os_string()),
        }
    }
    (kept, skipped)
}

/// A snapshot of the working tree, as a tree object in the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub tree: String,
    pub skipped: Vec<Skipped>,
}

/// What an attempt to snapshot produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotOutcome {
    /// Someone holds `index.lock` — most likely the agent, mid-commit. Not an
    /// error: the next trigger tries again.
    Busy,
    Taken(Snapshot),
}

/// The private index, deleted however the snapshot ends.
struct ScratchIndex(PathBuf);

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let mut lock = self.0.clone().into_os_string();
        lock.push(".lock");
        for path in [self.0.as_path(), Path::new(&lock)] {
            if let Err(err) = std::fs::remove_file(path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    warn!("Could not remove {}: {err}", path.display());
                }
            }
        }
    }
}

/// Gives the copied index the original's modification time.
///
/// Git trusts an index entry whose size and mtime still match the file —
/// unless the entry is not older than the index file itself ("racily clean"),
/// in which case it compares content. A copy made now would look newer than
/// every entry, switching that guard off: a file rewritten at the same size
/// within one filesystem timestamp tick of the last `git add` would then be
/// missed. Keeping the original's mtime keeps git's judgement the same as for
/// the real index.
fn keep_index_mtime(original: &Path, copy: &Path) -> Result<(), String> {
    let modified = std::fs::metadata(original)
        .and_then(|meta| meta.modified())
        .map_err(|err| format!("Could not read the index's time: {err}"))?;
    std::fs::File::options()
        .write(true)
        .open(copy)
        .and_then(|file| file.set_modified(modified))
        .map_err(|err| format!("Could not set the snapshot index's time: {err}"))
}

/// Size of `path` without following a final symlink; `None` if it is gone or
/// is neither a regular file nor a symlink.
fn untracked_size(path: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let kind = meta.file_type();
    (kind.is_file() || kind.is_symlink()).then_some(meta.len())
}

fn update_index_batches(paths: &[OsString]) -> impl Iterator<Item = &[OsString]> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start == paths.len() {
            return None;
        }
        let mut end = start;
        let mut bytes = 0;
        while end < paths.len() && end - start < UPDATE_INDEX_BATCH {
            let next = paths[end].len() + 1 + std::mem::size_of::<usize>();
            // A single over-limit path must still reach git, which reports
            // its error; ordinary filesystem paths are much smaller.
            if end > start && bytes + next > UPDATE_INDEX_BYTES {
                break;
            }
            bytes += next;
            end += 1;
        }
        let batch = &paths[start..end];
        start = end;
        Some(batch)
    })
}

/// Snapshots `repo`'s working tree — tracked changes and untracked,
/// non-ignored files, less anything [`filter_untracked`] skips — into a tree
/// object, without touching the user's index. `tag` keeps concurrent
/// snapshots (one per tab) from sharing a private index.
pub fn snapshot_tree(repo: &RepoInfo, tag: &str) -> Result<SnapshotOutcome, String> {
    let mut lock = repo.index.clone().into_os_string();
    lock.push(".lock");
    if Path::new(&lock).exists() {
        debug!(
            "index.lock present in {}; skipping snapshot",
            repo.toplevel.display()
        );
        return Ok(SnapshotOutcome::Busy);
    }

    let work = repo.git_dir.join("agent-terminal");
    std::fs::create_dir_all(&work)
        .map_err(|err| format!("Could not create {}: {err}", work.display()))?;
    let scratch = ScratchIndex(work.join(format!("index-{tag}")));
    let env = [("GIT_INDEX_FILE", scratch.0.as_os_str())];
    let dir = repo.toplevel.as_path();

    let seed_from_head = || -> Result<(), String> {
        match std::fs::remove_file(&scratch.0) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("Could not reset the snapshot index: {err}")),
        }
        // No HEAD: a missing index file is an empty one.
        if repo.head.is_some() {
            git_raw(dir, ["read-tree", "HEAD"], &env, SNAPSHOT_TIMEOUT_SECS)?;
        }
        Ok(())
    };

    // Starting from a copy of the real index keeps its stat cache, so `add -u`
    // only re-hashes what changed. The copy must keep the original's mtime —
    // see keep_index_mtime (racy-clean). Git replaces the index by rename, so the
    // copy is of one whole version or another.
    match std::fs::copy(&repo.index, &scratch.0) {
        Ok(_) => keep_index_mtime(&repo.index, &scratch.0)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => seed_from_head()?,
        Err(err) => return Err(format!("Could not copy the index: {err}")),
    }

    let add_tracked = || {
        // The user's promise to git is not a promise to checkpoints. Clear
        // assume-unchanged only on our copy; skip-worktree stays in force.
        let listing = git_raw(
            dir,
            SNAPSHOT_CONFIG
                .iter()
                .copied()
                .chain(["ls-files", "-v", "-z"]),
            &env,
            SNAPSHOT_TIMEOUT_SECS,
        )?;
        let assumed: Vec<OsString> = listing
            .split(|b| *b == 0)
            .filter(|entry| entry.len() > 2 && entry[0].is_ascii_lowercase() && entry[1] == b' ')
            .map(|entry| OsStr::from_bytes(&entry[2..]).to_os_string())
            .collect();
        for batch in update_index_batches(&assumed) {
            let args = SNAPSHOT_CONFIG
                .iter()
                .map(OsString::from)
                .chain(["update-index", "--no-assume-unchanged", "--"].map(OsString::from))
                .chain(batch.iter().cloned());
            git_raw(dir, args, &env, SNAPSHOT_TIMEOUT_SECS)?;
        }
        let args = SNAPSHOT_CONFIG.iter().copied().chain(["add", "-u"]);
        git_raw(dir, args, &env, SNAPSHOT_TIMEOUT_SECS)
    };
    if let Err(first) = add_tracked() {
        // An index the copy could not use: start over from HEAD, once.
        warn!(
            "Snapshot of {} failed ({first}); retrying from HEAD",
            dir.display()
        );
        seed_from_head()?;
        add_tracked()?;
    }

    let listing = git_raw(
        dir,
        SNAPSHOT_CONFIG
            .iter()
            .copied()
            .chain(["ls-files", "-z", "--others", "--exclude-standard"]),
        &env,
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    let (kept, skipped) = filter_untracked(&listing, |p| untracked_size(&dir.join(p)));
    if !skipped.is_empty() {
        info!(
            "Snapshot of {} left out {} untracked path(s)",
            dir.display(),
            skipped.len()
        );
    }
    // update-index, not `add`: it takes paths literally (a `*` in a name is
    // not a glob), and with --remove a file deleted since the listing is
    // skipped instead of failing the whole snapshot.
    for batch in update_index_batches(&kept) {
        let args = SNAPSHOT_CONFIG
            .iter()
            .map(OsString::from)
            .chain(["update-index", "--add", "--remove", "--"].map(OsString::from))
            .chain(batch.iter().cloned());
        git_raw(dir, args, &env, SNAPSHOT_TIMEOUT_SECS)?;
    }

    let tree = trimmed(&git_raw(
        dir,
        SNAPSHOT_CONFIG.iter().copied().chain(["write-tree"]),
        &env,
        SNAPSHOT_TIMEOUT_SECS,
    )?);
    if tree.is_empty() {
        return Err("git write-tree returned nothing".to_string());
    }
    Ok(SnapshotOutcome::Taken(Snapshot { tree, skipped }))
}

/// The ref for checkpoint `seq` of tab `key`.
pub fn checkpoint_ref(key: u64, seq: u32) -> String {
    format!("{REF_ROOT}/{key}/{seq:04}")
}

/// The tab key and sequence number of a checkpoint ref; `None` for anything
/// else under [`REF_ROOT`].
pub fn parse_checkpoint_ref(refname: &str) -> Option<(u64, u32)> {
    let rest = refname.strip_prefix(REF_ROOT)?.strip_prefix('/')?;
    let (key, seq) = rest.split_once('/')?;
    if !seq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((key.parse().ok()?, seq.parse().ok()?))
}

/// One ref under [`REF_ROOT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEntry {
    pub refname: String,
    pub commit: String,
    pub tree: String,
    /// Committer time, seconds since the epoch.
    pub time: u64,
    /// The commit it was recorded on top of: the tab's previous checkpoint,
    /// or HEAD for its first. `None` before the repository's first commit.
    pub parent: Option<String>,
}

const REF_FORMAT: &str =
    "--format=%(refname)%00%(objectname)%00%(tree)%00%(committerdate:unix)%00%(parent)";

/// Parses `for-each-ref` output in [`REF_FORMAT`]. Malformed lines are dropped.
pub fn parse_ref_listing(stdout: &[u8]) -> Vec<RefEntry> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let refname = fields.next()?.to_string();
            let commit = fields.next()?.to_string();
            let tree = fields.next()?.to_string();
            let time = fields.next()?.trim().parse().ok()?;
            // Space-separated; a checkpoint has at most one.
            let parent = fields
                .next()
                .and_then(|p| p.split_whitespace().next())
                .map(str::to_string);
            (!refname.is_empty() && !commit.is_empty()).then_some(RefEntry {
                refname,
                commit,
                tree,
                time,
                parent,
            })
        })
        .collect()
}

/// Every ref under [`REF_ROOT`].
pub fn list_refs(repo: &RepoInfo) -> Result<Vec<RefEntry>, String> {
    let stdout = git_raw(
        &repo.toplevel,
        ["for-each-ref", REF_FORMAT, REF_ROOT],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    Ok(parse_ref_listing(&stdout))
}

/// Tab `key`'s checkpoints, oldest first, with their sequence numbers.
pub fn checkpoints_of(entries: &[RefEntry], key: u64) -> Vec<(u32, &RefEntry)> {
    let mut found: Vec<(u32, &RefEntry)> = entries
        .iter()
        .filter_map(|e| match parse_checkpoint_ref(&e.refname)? {
            (k, seq) if k == key => Some((seq, e)),
            _ => None,
        })
        .collect();
    found.sort_by_key(|(seq, _)| *seq);
    found
}

/// Refs to delete: any older than `cutoff` (seconds since the epoch), plus
/// tab `key`'s oldest checkpoints beyond `max_per_tab`. A fork's baseline
/// ([`fork_ref`]) is never among them: it lives as long as its thread.
pub fn refs_to_prune(
    entries: &[RefEntry],
    key: u64,
    max_per_tab: usize,
    cutoff: u64,
) -> Vec<String> {
    let mut doomed: Vec<String> = entries
        .iter()
        .filter(|e| e.time < cutoff && !is_fork_ref(&e.refname))
        .map(|e| e.refname.clone())
        .collect();
    let own = checkpoints_of(entries, key);
    let excess = own.len().saturating_sub(max_per_tab);
    for (_, entry) in own.into_iter().take(excess) {
        if !doomed.contains(&entry.refname) {
            doomed.push(entry.refname.clone());
        }
    }
    doomed
}

/// Records `tree` as a commit on top of `parent` (none for a first commit),
/// under a fixed identity: an unset `user.name` must not stop a checkpoint,
/// and signing must not prompt.
pub fn commit_tree(
    repo: &RepoInfo,
    tree: &str,
    parent: Option<&str>,
    message: &str,
) -> Result<String, String> {
    let mut args = vec!["-c", "commit.gpgsign=false", "commit-tree", tree];
    if let Some(parent) = parent {
        args.extend(["-p", parent]);
    }
    args.extend(["-m", message]);
    let env = [
        ("GIT_AUTHOR_NAME", OsStr::new(AUTHOR_NAME)),
        ("GIT_AUTHOR_EMAIL", OsStr::new(AUTHOR_EMAIL)),
        ("GIT_COMMITTER_NAME", OsStr::new(AUTHOR_NAME)),
        ("GIT_COMMITTER_EMAIL", OsStr::new(AUTHOR_EMAIL)),
    ];
    let commit = trimmed(&git_raw(&repo.toplevel, args, &env, SNAPSHOT_TIMEOUT_SECS)?);
    if commit.is_empty() {
        return Err("git commit-tree returned nothing".to_string());
    }
    Ok(commit)
}

/// Points `refname` at `commit`, refusing if the ref already exists — an
/// empty old value means "must not exist" — so nothing is ever overwritten.
pub fn create_ref(repo: &RepoInfo, refname: &str, commit: &str) -> Result<(), String> {
    git_raw(
        &repo.toplevel,
        ["update-ref", refname, commit, ""],
        &[],
        QUERY_TIMEOUT_SECS,
    )
    .map(|_| ())
}

/// Deletes `refname` itself: a symbolic ref here must never take the branch it points at with
/// it. With `expected`, only while the ref still holds that object id, checked by git as it
/// deletes.
pub fn delete_ref(repo: &RepoInfo, refname: &str, expected: Option<&str>) -> Result<(), String> {
    let mut args = vec!["update-ref", "--no-deref", "-d", refname];
    args.extend(expected);
    git_raw(&repo.toplevel, args, &[], QUERY_TIMEOUT_SECS).map(|_| ())
}

/// A checkpoint that was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub seq: u32,
    pub refname: String,
    pub commit: String,
    pub tree: String,
}

/// What [`take_checkpoint`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointOutcome {
    /// The index was locked; try again at the next trigger.
    Busy,
    /// Nothing changed since the tab's last checkpoint.
    Unchanged,
    Created(Checkpoint, Vec<Skipped>),
}

fn checkpoint_message(seq: u32, key: u64, label: &str, skipped: &[Skipped]) -> String {
    let mut message = format!("checkpoint {seq} · tab {key} · {label}");
    if !skipped.is_empty() {
        message.push_str("\n\nNot captured:\n");
        for entry in skipped.iter().take(MAX_SKIPPED_IN_MESSAGE) {
            message.push_str(&format!("- {entry}\n"));
        }
        if skipped.len() > MAX_SKIPPED_IN_MESSAGE {
            message.push_str(&format!(
                "- … {} more\n",
                skipped.len() - MAX_SKIPPED_IN_MESSAGE
            ));
        }
    }
    message
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Snapshots `repo` and, if anything changed since tab `key`'s last
/// checkpoint, records the next one. `label` names the tab's profile in the
/// commit message. Pruning failures are logged, not returned: a checkpoint
/// that was written succeeded.
pub fn take_checkpoint(
    repo: &RepoInfo,
    key: u64,
    label: &str,
) -> Result<CheckpointOutcome, String> {
    take_checkpoint_capped(repo, key, label, MAX_CHECKPOINTS_PER_TAB)
}

fn take_checkpoint_capped(
    repo: &RepoInfo,
    key: u64,
    label: &str,
    max_per_tab: usize,
) -> Result<CheckpointOutcome, String> {
    let snapshot = match snapshot_tree(repo, &key.to_string())? {
        SnapshotOutcome::Busy => return Ok(CheckpointOutcome::Busy),
        SnapshotOutcome::Taken(snapshot) => snapshot,
    };
    let entries = list_refs(repo)?;
    let own = checkpoints_of(&entries, key);
    let last = own.last().map(|(seq, entry)| (*seq, *entry));
    if last.is_some_and(|(_, entry)| entry.tree == snapshot.tree) {
        return Ok(CheckpointOutcome::Unchanged);
    }

    let seq = last.map_or(1, |(seq, _)| seq.saturating_add(1));
    let parent = last
        .map(|(_, entry)| entry.commit.as_str())
        .or(repo.head.as_deref());
    let message = checkpoint_message(seq, key, label, &snapshot.skipped);
    let commit = commit_tree(repo, &snapshot.tree, parent, &message)?;
    let refname = checkpoint_ref(key, seq);
    create_ref(repo, &refname, &commit)?;
    debug!("Checkpoint {refname} -> {commit}");

    let parent = parent.map(str::to_string);
    let mut entries = entries;
    entries.push(RefEntry {
        refname: refname.clone(),
        commit: commit.clone(),
        tree: snapshot.tree.clone(),
        time: now_unix(),
        parent,
    });
    let cutoff = now_unix().saturating_sub(RETENTION.as_secs());
    for doomed in refs_to_prune(&entries, key, max_per_tab, cutoff) {
        if let Err(err) = delete_ref(repo, &doomed, None) {
            warn!("Could not prune {doomed}: {err}");
        }
    }

    Ok(CheckpointOutcome::Created(
        Checkpoint {
            seq,
            refname,
            commit,
            tree: snapshot.tree,
        },
        snapshot.skipped,
    ))
}

/// Flags for every diff shown in the panel. A configured external diff or
/// textconv filter could run anything, and slowly; the panel wants git's own
/// output. Renames are detected so a move reads as one. Starts with the
/// subcommand: these are `diff` options, not git's.
const DIFF: &[&str] = &["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-M"];

/// Above this many changed lines the diff text is not fetched at all, only
/// its file list: a diff that size is not one to read in the panel. Memory is
/// bounded apart from this, by [`capped_diff`].
const MAX_FETCHED_DIFF_LINES: u64 = 200_000;

/// The empty tree's id in this repository's hash (SHA-1 or SHA-256), the
/// base for a diff that has no parent to start from.
pub fn empty_tree(repo: &RepoInfo) -> Result<String, String> {
    let id = trimmed(&git_raw(
        &repo.toplevel,
        ["hash-object", "-t", "tree", "/dev/null"],
        &[],
        QUERY_TIMEOUT_SECS,
    )?);
    if id.is_empty() {
        return Err("git hash-object returned nothing".to_string());
    }
    Ok(id)
}

/// A diff ready for the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabDiff {
    pub stats: Vec<crate::diff::FileStat>,
    /// Capped; empty when the diff is too large to fetch.
    pub text: String,
    /// Lines of diff text not shown.
    pub omitted_lines: usize,
    /// Set when the text was not fetched because the diff is so large.
    pub too_large: bool,
    /// What Undo would restore the working tree to: the diff's left side,
    /// for the checkpoint bases only.
    pub undo_to: Option<String>,
    /// The diff's left side: what an external tool's `{old}` is read from.
    pub from: String,
    /// The right side when it is a checkpoint (the "last turn" base); `None` when it is the
    /// working tree as it is now.
    pub to_checkpoint: Option<String>,
}

/// What the panel can show for a tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffOutcome {
    NotRepo,
    /// A reason this base has nothing to show yet.
    Unavailable(String),
    Ready(TabDiff),
}

/// Finds the target primary branch commit (e.g. origin/HEAD, main, master) for a repository.
pub fn find_target_branch(repo: &RepoInfo) -> Option<String> {
    use std::ffi::OsStr;
    if let Ok(out) = git_raw(
        &repo.toplevel,
        [
            OsStr::new("symbolic-ref"),
            OsStr::new("--short"),
            OsStr::new("refs/remotes/origin/HEAD"),
        ],
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    ) {
        let name = String::from_utf8_lossy(&out).trim().to_string();
        if !name.is_empty() {
            if let Ok(rev) = git_raw(
                &repo.toplevel,
                [
                    OsStr::new("rev-parse"),
                    OsStr::new("--verify"),
                    OsStr::new(&name),
                ],
                &[],
                SNAPSHOT_TIMEOUT_SECS,
            ) {
                let r = String::from_utf8_lossy(&rev).trim().to_string();
                if crate::filediff::is_object_id(&r) {
                    return Some(r);
                }
            }
        }
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if let Ok(rev) = git_raw(
            &repo.toplevel,
            [
                OsStr::new("rev-parse"),
                OsStr::new("--verify"),
                OsStr::new(candidate),
            ],
            &[],
            SNAPSHOT_TIMEOUT_SECS,
        ) {
            let r = String::from_utf8_lossy(&rev).trim().to_string();
            if crate::filediff::is_object_id(&r) {
                return Some(r);
            }
        }
    }
    None
}

/// Tab `key`'s checkpoints as the diff ranges need them, oldest first.
fn checkpoint_commits(
    repo: &RepoInfo,
    key: u64,
) -> Result<Vec<crate::diff::CheckpointCommit>, String> {
    let entries = list_refs(repo)?;
    Ok(checkpoints_of(&entries, key)
        .into_iter()
        .map(|(_, entry)| crate::diff::CheckpointCommit {
            commit: entry.commit.clone(),
            parent: entry.parent.clone(),
        })
        .collect())
}

/// What tab `key`'s session has changed so far: files, lines added and lines deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionStat {
    pub files: usize,
    pub added: u64,
    pub deleted: u64,
}

/// Counts what tab `key`'s session changed, from where it started ([`crate::diff::SessionStart`])
/// to the working tree now: numstat only, never the diff text. `Ok(None)`: no repository, no
/// checkpoint yet, or git busy (the last count stands). Blocking.
pub fn session_stat(
    dir: &Path,
    key: u64,
    start: &crate::diff::SessionStart,
) -> Result<Option<SessionStat>, String> {
    if *start == crate::diff::SessionStart::NotStarted {
        return Ok(None);
    }
    let Some(repo) = discover(dir)? else {
        return Ok(None);
    };
    let checkpoints = checkpoint_commits(&repo, key)?;
    let Some(current) = fresh_snapshot(&repo, &format!("stat-{key}"))? else {
        return Ok(None);
    };
    let empty = empty_tree(&repo)?;
    let Ok((from, to)) = crate::diff::diff_range(
        crate::diff::DiffBase::ThisTab,
        start,
        repo.head.as_deref(),
        &checkpoints,
        &current,
        &empty,
        None,
    ) else {
        return Ok(None);
    };
    numstat_totals(&repo, &from, &to).map(Some)
}

/// What a diff says when someone holds `index.lock`.
const GIT_BUSY: &str = "Git is busy in this repository; refresh in a moment";

/// Snapshots the working tree through a private index unique to this call; `None` when git is busy.
fn fresh_snapshot(repo: &RepoInfo, purpose: &str) -> Result<Option<String>, String> {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(match snapshot_tree(repo, &format!("{purpose}-{call}"))? {
        SnapshotOutcome::Taken(snapshot) => Some(snapshot.tree),
        SnapshotOutcome::Busy => None,
    })
}

/// Files, lines added and lines deleted from `from` to `to`, from numstat alone.
fn numstat_totals(repo: &RepoInfo, from: &str, to: &str) -> Result<SessionStat, String> {
    let numstat = git_raw(
        &repo.toplevel,
        DIFF.iter().copied().chain(["--numstat", "-z", from, to]),
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    let stats = crate::diff::parse_numstat(&numstat);
    let (files, added, deleted) = crate::diff::totals(&stats);
    Ok(SessionStat {
        files,
        added,
        deleted,
    })
}

/// What changed in the repository at `toplevel` since `rev` (a commit or tree: a turn's
/// baseline), to the working tree now: numstat only, untracked files included, secret-looking
/// ones never captured. `Ok(None)`: no repository there any more, or git busy. Blocking.
pub fn changes_since(
    toplevel: &Path,
    rev: &str,
) -> Result<Option<Vec<crate::diff::FileStat>>, String> {
    let Some(repo) = discover(toplevel)? else {
        return Ok(None);
    };
    let Some(current) = fresh_snapshot(&repo, "turn-end")? else {
        return Ok(None);
    };
    let numstat = git_raw(
        &repo.toplevel,
        DIFF.iter()
            .copied()
            .chain(["--numstat", "-z", rev, &current]),
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    Ok(Some(crate::diff::parse_numstat(&numstat)))
}

/// What changed in the repository at `toplevel` from `from` to `to` (two recorded states:
/// commits or trees), per file: a turn that ended when the next one began, whose own end is that
/// turn's baseline. `None` outside a repository. Blocking.
pub fn changes_between(
    toplevel: &Path,
    from: &str,
    to: &str,
) -> Result<Option<Vec<crate::diff::FileStat>>, String> {
    let Some(repo) = discover(toplevel)? else {
        return Ok(None);
    };
    let numstat = git_raw(
        &repo.toplevel,
        DIFF.iter().copied().chain(["--numstat", "-z", from, to]),
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    Ok(Some(crate::diff::parse_numstat(&numstat)))
}

/// Builds the diff for tab `key`, rooted in `dir`, against `base`; `start` is where its session
/// began ([`crate::diff::SessionStart`]). Blocking.
pub fn tab_diff(
    dir: &Path,
    key: u64,
    base: crate::diff::DiffBase,
    start: &crate::diff::SessionStart,
) -> Result<DiffOutcome, String> {
    use crate::diff::DiffBase;

    let Some(repo) = discover(dir)? else {
        return Ok(DiffOutcome::NotRepo);
    };
    let checkpoints = checkpoint_commits(&repo, key)?;
    let mut outcome = diff_against(&repo, base, start, &checkpoints, &format!("diff-{key}"))?;
    if let DiffOutcome::Ready(diff) = &mut outcome {
        // Undo goes back to the diff's left side. Not offered for Uncommitted or TargetBranch,
        // where that would throw away unstaged or branch work.
        diff.undo_to = (base != DiffBase::Uncommitted && base != DiffBase::TargetBranch)
            .then(|| diff.from.clone());
    }
    Ok(outcome)
}

/// The diff in `repo` for `base` from the left side `start` and `checkpoints` place, offering no Undo.
fn diff_against(
    repo: &RepoInfo,
    base: crate::diff::DiffBase,
    start: &crate::diff::SessionStart,
    checkpoints: &[crate::diff::CheckpointCommit],
    purpose: &str,
) -> Result<DiffOutcome, String> {
    use crate::diff::{DiffBase, Unavailable};

    let current = if base == DiffBase::LastTurn {
        String::new()
    } else {
        match fresh_snapshot(repo, purpose)? {
            Some(tree) => tree,
            None => return Ok(DiffOutcome::Unavailable(GIT_BUSY.to_string())),
        }
    };
    let target_branch = if base == DiffBase::TargetBranch {
        find_target_branch(repo)
    } else {
        None
    };
    let empty = empty_tree(repo)?;
    let (from, to) = match crate::diff::diff_range(
        base,
        start,
        repo.head.as_deref(),
        checkpoints,
        &current,
        &empty,
        target_branch.as_deref(),
    ) {
        Ok(range) => range,
        Err(Unavailable::NoCheckpoints) => {
            return Ok(DiffOutcome::Unavailable(
                "No checkpoints in this tab yet".to_string(),
            ))
        }
        Err(Unavailable::NoTargetBranch) => {
            return Ok(DiffOutcome::Unavailable(
                "No main or master branch found in this repository".to_string(),
            ))
        }
    };

    let mut diff = diff_trees(repo, &from, &to)?;
    diff.to_checkpoint = (base == DiffBase::LastTurn).then_some(to);
    Ok(DiffOutcome::Ready(diff))
}

/// The diff from tree (or commit) `from` to `to` in `repo`: its file stats, and its text cut
/// to the panel's caps ([`crate::diff::truncate`]), or not fetched at all past
/// [`MAX_FETCHED_DIFF_LINES`]. Git's own diff only ([`DIFF`]: no external diff, no textconv
/// filter). Offers no Undo and names no checkpoint. Blocking.
pub fn diff_trees(repo: &RepoInfo, from: &str, to: &str) -> Result<TabDiff, String> {
    let numstat = git_raw(
        &repo.toplevel,
        DIFF.iter().copied().chain(["--numstat", "-z", from, to]),
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    let stats = crate::diff::parse_numstat(&numstat);
    let (_, added, deleted) = crate::diff::totals(&stats);
    if added + deleted > MAX_FETCHED_DIFF_LINES {
        return Ok(TabDiff {
            stats,
            text: String::new(),
            omitted_lines: 0,
            too_large: true,
            undo_to: None,
            from: from.to_owned(),
            to_checkpoint: None,
        });
    }
    let (raw, dropped) = capped_diff(repo, from, to)?;
    let full = String::from_utf8_lossy(&raw);
    let (kept, mut omitted_lines) = crate::diff::truncate(
        &full,
        crate::diff::MAX_DIFF_BYTES,
        crate::diff::MAX_DIFF_LINES,
    );
    if dropped > 0 {
        // A capture cut inside a line has counted that line already.
        omitted_lines += dropped - usize::from(!raw.ends_with(b"\n"));
    }
    Ok(TabDiff {
        stats,
        text: kept.to_string(),
        omitted_lines,
        too_large: false,
        undo_to: None,
        from: from.to_owned(),
        to_checkpoint: None,
    })
}

/// The diff's text from `from` to `to`, no more of it held than the panel could show: one byte
/// past [`crate::diff::MAX_DIFF_BYTES`], so a cut capture never passes for a whole one. The rest
/// is read and dropped, and the second value counts its newlines. A line count alone does not
/// bound this: one line can be any length.
fn capped_diff(repo: &RepoInfo, from: &str, to: &str) -> Result<(Vec<u8>, usize), String> {
    let (output, dropped) = run_command_capped(
        command(&repo.toplevel, DIFF.iter().copied().chain([from, to]), &[]),
        "git",
        SNAPSHOT_TIMEOUT_SECS,
        crate::diff::MAX_DIFF_BYTES + 1,
    )?;
    if output.status.success() {
        Ok((output.stdout, dropped))
    } else {
        Err(failure_message(&output.stderr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(refname: &str, tree: &str, time: u64) -> RefEntry {
        RefEntry {
            refname: refname.to_string(),
            commit: format!("c-{refname}"),
            tree: tree.to_string(),
            time,
            parent: None,
        }
    }

    #[test]
    fn rev_parse_answer_resolves_a_relative_index_against_the_dir() {
        let out = b"/repo\n/repo/.git\n.git/index\n";
        let (top, git_dir, index) = parse_rev_parse(out, Path::new("/repo/sub")).unwrap();
        assert_eq!(top, PathBuf::from("/repo"));
        assert_eq!(git_dir, PathBuf::from("/repo/.git"));
        assert_eq!(index, PathBuf::from("/repo/sub/.git/index"));

        let out = b"/wt\n/repo/.git/worktrees/wt\n/repo/.git/worktrees/wt/index\n";
        let (_, _, index) = parse_rev_parse(out, Path::new("/wt")).unwrap();
        assert_eq!(index, PathBuf::from("/repo/.git/worktrees/wt/index"));

        assert!(parse_rev_parse(b"/repo\n", Path::new("/repo")).is_none());
    }

    #[test]
    fn update_index_batches_bound_both_argument_count_and_bytes() {
        let short: Vec<OsString> = (0..2500).map(|i| format!("file-{i}").into()).collect();
        let batches: Vec<_> = update_index_batches(&short).collect();
        assert_eq!(batches[0].len(), 2000);
        assert_eq!(batches.concat(), short);
        let long: Vec<OsString> = (0..2500)
            .map(|i| format!("{}/file-{i}", "x".repeat(4000)).into())
            .collect();
        let batches: Vec<_> = update_index_batches(&long).collect();
        assert_eq!(batches.concat(), long);
        assert!(batches.iter().all(|batch| batch
            .iter()
            .map(|p| p.len() + 1 + std::mem::size_of::<usize>())
            .sum::<usize>()
            <= 64 * 1024));
    }

    #[test]
    fn rev_parse_failure_does_not_call_missing_records_a_line_break() {
        for output in [b"/repo\n".as_slice(), b"/repo\n/repo/.git\n"] {
            assert_eq!(
                rev_parse_failure(output),
                "git rev-parse gave an unexpected answer"
            );
        }
        for output in [
            b"/repo\n\n.git/index\n".as_slice(),
            b"/repo/a\nb\n/repo/.git\n.git/index\n",
        ] {
            assert!(rev_parse_failure(output).contains("path contains a line break"));
        }
    }

    #[test]
    fn a_path_with_a_newline_is_refused_not_misread() {
        assert!(
            parse_rev_parse(b"/repo/a\nb\n/repo/.git\n.git/index\n", Path::new("/repo")).is_none()
        );
        assert!(parse_rev_parse(
            b"/repo/a\n\n/external/git\n/external/git/index\n",
            Path::new("/repo")
        )
        .is_none());
    }

    #[test]
    fn secret_paths_are_recognised_case_insensitively() {
        for path in [
            ".env",
            "app/.env.local",
            "server.PEM",
            "tls.key",
            "id_ed25519",
            "id_rsa.pub",
            "credentials.json",
            "vault.kdbx",
            "terraform.tfstate.backup",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".htpasswd",
            "token",
            "tokens.json",
            "gh.token",
            "api.secret",
            "secrets.yaml",
            "client_secret_123.json",
            "service-account-prod.json",
            "AuthKey_ABC.p8",
            "release.jks",
            "upload.keystore",
            "vpn.ovpn",
            "backup.gpg",
            "signing.asc",
            "home/.ssh/config",
            ".aws/config",
            "x/.gnupg/pubring.kbx",
            ".kube/config",
            ".docker/config.json",
        ] {
            assert!(is_secret_path(Path::new(path)), "{path}");
        }
        for path in [
            "main.rs",
            "keyboard.rs",
            "environment.md",
            "README.md",
            "src/tokenizer.rs",
            "src/secret_sharing.rs",
            "docs/ssh.md",
            "identity.rs",
        ] {
            assert!(!is_secret_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn inherited_repository_redirects_are_stripped() {
        // A terminal started from inside a git hook inherits these; honouring
        // them would snapshot, or write refs into, some other repository.
        let cmd = command(Path::new("/"), ["status"], &[]);
        let envs: Vec<_> = cmd.get_envs().collect();
        for var in REDIRECTING_VARS {
            assert!(
                envs.contains(&(OsStr::new(var), None)),
                "{var} is not removed"
            );
        }
        assert!(envs.contains(&(OsStr::new("GIT_OPTIONAL_LOCKS"), Some(OsStr::new("0")))));
        // A caller's own GIT_INDEX_FILE is applied after the strip.
        let cmd = command(
            Path::new("/"),
            ["status"],
            &[("GIT_INDEX_FILE", OsStr::new("/tmp/i"))],
        );
        let index = cmd
            .get_envs()
            .filter(|(k, _)| *k == OsStr::new("GIT_INDEX_FILE"))
            .last()
            .and_then(|(_, v)| v);
        assert_eq!(index, Some(OsStr::new("/tmp/i")));
    }

    #[test]
    fn untracked_filter_skips_nested_repos_secrets_and_large_files() {
        let listing = b"src/new.rs\0vendor/x/\0newdir/.env\0big.bin\0gone.txt\0";
        let size = |p: &Path| match p.to_str()? {
            "big.bin" => Some(MAX_UNTRACKED_BYTES + 1),
            "gone.txt" => None,
            _ => Some(10),
        };
        let (kept, skipped) = filter_untracked(listing, size);
        assert_eq!(kept, vec![OsString::from("src/new.rs")]);
        let reasons: Vec<_> = skipped
            .iter()
            .map(|s| (s.path.as_str(), &s.reason))
            .collect();
        assert_eq!(
            reasons,
            vec![
                ("vendor/x/", &SkipReason::NestedRepo),
                ("newdir/.env", &SkipReason::Secret),
                ("big.bin", &SkipReason::TooLarge(MAX_UNTRACKED_BYTES + 1)),
                ("gone.txt", &SkipReason::Unreadable),
            ]
        );
    }

    #[test]
    fn untracked_filter_caps_the_file_count() {
        let listing: Vec<u8> = (0..MAX_UNTRACKED_FILES + 3)
            .flat_map(|i| format!("f{i}\0").into_bytes())
            .collect();
        let (kept, skipped) = filter_untracked(&listing, |_| Some(1));
        assert_eq!(kept.len(), MAX_UNTRACKED_FILES);
        assert_eq!(skipped.len(), 3);
        assert!(skipped.iter().all(|s| s.reason == SkipReason::OverCount));
    }

    #[test]
    fn checkpoint_refs_round_trip_and_reject_other_names() {
        let name = checkpoint_ref(42, 7);
        assert_eq!(name, "refs/agent-terminal/42/0007");
        assert_eq!(parse_checkpoint_ref(&name), Some((42, 7)));
        assert_eq!(
            parse_checkpoint_ref("refs/agent-terminal/42/12345"),
            Some((42, 12345))
        );
        assert_eq!(
            parse_checkpoint_ref("refs/agent-terminal/42/pre-restore-1"),
            None
        );
        assert_eq!(parse_checkpoint_ref("refs/heads/main"), None);
        assert_eq!(parse_checkpoint_ref("refs/agent-terminal/x/0001"), None);
    }

    #[test]
    fn ref_listing_parses_and_drops_malformed_lines() {
        let out = b"refs/agent-terminal/1/0001\x00abc\x00def\x001700000000\x00p1\n\
                    refs/agent-terminal/1/0002\x00ghi\x00jkl\x001700000001\x00\n\
                    garbage\n";
        assert_eq!(
            parse_ref_listing(out),
            vec![
                RefEntry {
                    refname: "refs/agent-terminal/1/0001".into(),
                    commit: "abc".into(),
                    tree: "def".into(),
                    time: 1_700_000_000,
                    parent: Some("p1".into()),
                },
                RefEntry {
                    refname: "refs/agent-terminal/1/0002".into(),
                    commit: "ghi".into(),
                    tree: "jkl".into(),
                    time: 1_700_000_001,
                    parent: None,
                },
            ]
        );
    }

    #[test]
    fn pruning_takes_expired_refs_and_the_tabs_oldest_past_the_cap() {
        let entries = vec![
            entry("refs/agent-terminal/1/0003", "t3", 300),
            entry("refs/agent-terminal/1/0001", "t1", 100),
            entry("refs/agent-terminal/1/0002", "t2", 200),
            entry("refs/agent-terminal/2/0001", "u1", 50),
            entry("refs/agent-terminal/2/0002", "u2", 400),
        ];
        let doomed = refs_to_prune(&entries, 1, 2, 60);
        assert_eq!(
            doomed,
            vec![
                "refs/agent-terminal/2/0001".to_string(),
                "refs/agent-terminal/1/0001".to_string(),
            ]
        );
        // A ref both expired and over the cap is listed once.
        assert_eq!(refs_to_prune(&entries, 1, 2, 150).len(), 2);
    }

    #[test]
    fn checkpoint_message_caps_the_skipped_list() {
        let skipped: Vec<Skipped> = (0..MAX_SKIPPED_IN_MESSAGE + 2)
            .map(|i| Skipped {
                path: format!("f{i}"),
                reason: SkipReason::Secret,
            })
            .collect();
        let message = checkpoint_message(3, 9, "Claude", &skipped);
        assert!(message.starts_with("checkpoint 3 · tab 9 · Claude\n\nNot captured:\n"));
        assert!(message.ends_with("- … 2 more\n"));
        assert_eq!(
            checkpoint_message(1, 9, "Claude", &[]),
            "checkpoint 1 · tab 9 · Claude"
        );
    }

    /// Tests against a real repository. Skipped when git is not installed.
    mod repo {
        use super::super::*;
        use std::fs;

        use crate::test_support::{git as sh, git_or_skip, init_repo_at};

        fn new_repo() -> Option<tempfile::TempDir> {
            if !git_or_skip() {
                return None;
            }
            let dir = tempfile::tempdir().unwrap();
            init_repo_at(
                dir.path(),
                &[
                    ("a.txt", b"one\n"),
                    ("gone.txt", b"bye\n"),
                    (".gitignore", b"ignored/\n"),
                ],
            );
            Some(dir)
        }

        fn tree_files(dir: &Path, tree: &str) -> Vec<String> {
            let listing = sh(dir, &["ls-tree", "-r", "--name-only", tree]);
            listing.lines().map(str::to_string).collect()
        }

        fn blob(dir: &Path, tree: &str, path: &str) -> String {
            sh(dir, &["cat-file", "-p", &format!("{tree}:{path}")])
        }

        /// Everything a snapshot must leave alone.
        fn user_state(dir: &Path, repo: &RepoInfo) -> (Vec<u8>, String, String, String) {
            let mut files = Vec::new();
            for entry in walk(dir) {
                files.push(entry);
            }
            files.sort();
            (
                fs::read(&repo.index).unwrap_or_default(),
                sh(dir, &["rev-parse", "HEAD"]),
                sh(dir, &["stash", "list"]),
                files.join("\n"),
            )
        }

        fn walk(dir: &Path) -> Vec<String> {
            let mut out = Vec::new();
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                for e in fs::read_dir(&d).unwrap() {
                    let e = e.unwrap();
                    let p = e.path();
                    if p.file_name().is_some_and(|n| n == ".git") {
                        continue;
                    }
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        let body = fs::read(&p).unwrap_or_default();
                        out.push(format!("{}:{}", p.display(), body.len()));
                    }
                }
            }
            out
        }

        fn taken(outcome: SnapshotOutcome) -> Snapshot {
            match outcome {
                SnapshotOutcome::Taken(s) => s,
                SnapshotOutcome::Busy => panic!("unexpected Busy"),
            }
        }

        fn make_changes(dir: &Path) {
            fs::write(dir.join("a.txt"), "two\n").unwrap();
            fs::remove_file(dir.join("gone.txt")).unwrap();
            fs::create_dir_all(dir.join("newdir")).unwrap();
            fs::write(dir.join("newdir/ok.txt"), "ok\n").unwrap();
            fs::write(dir.join("newdir/.env"), "TOKEN=x\n").unwrap();
            fs::write(
                dir.join("newdir/big.bin"),
                vec![0u8; (MAX_UNTRACKED_BYTES + 1) as usize],
            )
            .unwrap();
            // Names that break naive argument or pathspec handling: a glob
            // character, a leading dash, and bytes that are not UTF-8.
            fs::write(dir.join("odd *name.txt"), "glob\n").unwrap();
            fs::write(dir.join("-dash.txt"), "dash\n").unwrap();
            fs::write(dir.join(OsStr::from_bytes(b"bad\xff.txt")), "bytes\n").unwrap();
            fs::create_dir_all(dir.join("ignored")).unwrap();
            fs::write(dir.join("ignored/x.txt"), "x\n").unwrap();
        }

        fn check_snapshot(dir: &Path, repo: &RepoInfo) {
            make_changes(dir);
            let before = user_state(dir, repo);
            let snap = taken(snapshot_tree(repo, "t").unwrap());
            assert_eq!(user_state(dir, repo), before, "snapshot touched user state");

            let files = tree_files(dir, &snap.tree);
            assert!(files.contains(&"newdir/ok.txt".to_string()), "{files:?}");
            assert!(files.contains(&"odd *name.txt".to_string()), "{files:?}");
            assert!(files.contains(&"-dash.txt".to_string()), "{files:?}");
            // ls-tree quotes a non-UTF-8 name as an octal escape.
            assert!(files.iter().any(|f| f.contains("bad")), "{files:?}");
            assert!(!files.contains(&"gone.txt".to_string()), "{files:?}");
            assert!(!files.contains(&"newdir/.env".to_string()), "{files:?}");
            assert!(!files.contains(&"newdir/big.bin".to_string()), "{files:?}");
            assert!(
                !files.iter().any(|f| f.starts_with("ignored/")),
                "{files:?}"
            );
            assert_eq!(blob(dir, &snap.tree, "a.txt"), "two");
            let reasons: Vec<_> = snap.skipped.iter().map(|s| &s.reason).collect();
            assert!(reasons.contains(&&SkipReason::Secret));
            assert!(reasons.iter().any(|r| matches!(r, SkipReason::TooLarge(_))));
            // The private index is cleaned up.
            assert!(!repo.git_dir.join("agent-terminal/index-t").exists());
        }

        #[test]
        fn an_assume_unchanged_edit_is_captured() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            sh(dir, &["update-index", "--assume-unchanged", "--", "a.txt"]);
            fs::write(dir.join("a.txt"), "edited while assumed unchanged\n").unwrap();
            let repo = discover(dir).unwrap().unwrap();
            let snap = taken(snapshot_tree(&repo, "assumed").unwrap());
            assert_eq!(
                blob(dir, &snap.tree, "a.txt"),
                "edited while assumed unchanged"
            );
        }

        #[test]
        fn the_real_index_keeps_its_assume_unchanged_bits() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            sh(dir, &["update-index", "--split-index"]);
            sh(dir, &["update-index", "--assume-unchanged", "--", "a.txt"]);
            fs::write(dir.join("a.txt"), "edited\n").unwrap();
            let repo = discover(dir).unwrap().unwrap();
            let before = user_state(dir, &repo);
            let bits = sh(dir, &["ls-files", "-v"]);
            assert!(bits.contains("h a.txt"));
            let snap = taken(snapshot_tree(&repo, "bits").unwrap());
            assert_eq!(user_state(dir, &repo), before);
            assert_eq!(sh(dir, &["ls-files", "-v"]), bits);
            assert_eq!(blob(dir, &snap.tree, "a.txt"), "edited");
        }

        #[test]
        fn skip_worktree_entries_are_not_recorded_as_deleted() {
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            sh(dir, &["update-index", "--skip-worktree", "--", "gone.txt"]);
            fs::remove_file(dir.join("gone.txt")).unwrap();
            let repo = discover(dir).unwrap().unwrap();
            let before = user_state(dir, &repo);
            let snap = taken(snapshot_tree(&repo, "sparse").unwrap());
            assert_eq!(blob(dir, &snap.tree, "gone.txt"), "bye");
            assert_eq!(user_state(dir, &repo), before);
            assert!(sh(dir, &["ls-files", "-v"]).contains("S gone.txt"));
        }

        #[test]
        fn discovery_refuses_a_repository_path_with_a_newline() {
            if !git_installed() {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("a\nb");
            fs::create_dir(&dir).unwrap();
            sh(&dir, &["init", "-q"]);
            let err = discover(&dir).unwrap_err();
            assert_eq!(
                err,
                "This repository's path contains a line break, which checkpoints do not support"
            );
            // A trailing newline creates an empty record. An external git
            // directory keeps the other two paths free of line breaks.
            let dir = tmp.path().join("trailing\n");
            let git_dir = tmp.path().join("external-git");
            fs::create_dir(&dir).unwrap();
            sh(
                &dir,
                &[
                    "init",
                    "-q",
                    "--separate-git-dir",
                    git_dir.to_str().unwrap(),
                ],
            );
            assert_eq!(discover(&dir).unwrap_err(), err);
        }

        #[test]
        fn snapshot_captures_changes_and_leaves_user_state_alone() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            check_snapshot(tmp.path(), &repo);
        }

        /// The trees of `a.txt` holding `old`, then `new`.
        fn two_trees(dir: &Path, old: &[u8], new: &[u8]) -> (String, String) {
            let tree = |content: &[u8]| {
                fs::write(dir.join("a.txt"), content).unwrap();
                sh(dir, &["add", "a.txt"]);
                sh(dir, &["write-tree"])
            };
            (tree(old), tree(new))
        }

        #[test]
        fn a_huge_one_line_diff_is_captured_under_the_cap() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            let (from, to) = two_trees(tmp.path(), b"small\n", &vec![b'x'; 50 << 20]);
            let (raw, _) = capped_diff(&repo, &from, &to).unwrap();
            assert!(
                raw.len() <= crate::diff::MAX_DIFF_BYTES + 1,
                "{}",
                raw.len()
            );
            let diff = diff_trees(&repo, &from, &to).unwrap();
            assert!(diff.text.len() <= crate::diff::MAX_DIFF_BYTES);
            assert!(diff.omitted_lines > 0);
        }

        #[test]
        fn lines_dropped_from_the_capture_are_still_counted_as_omitted() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            let long: String = (0..40_000).map(|i| format!("{i:0>99}\n")).collect();
            let (from, to) = two_trees(tmp.path(), b"small\n", long.as_bytes());
            let whole = git_raw(
                &repo.toplevel,
                DIFF.iter().copied().chain([from.as_str(), to.as_str()]),
                &[],
                SNAPSHOT_TIMEOUT_SECS,
            )
            .unwrap();
            let diff = diff_trees(&repo, &from, &to).unwrap();
            let total = String::from_utf8_lossy(&whole).lines().count();
            assert_eq!(diff.text.lines().count() + diff.omitted_lines, total);
        }

        #[test]
        fn snapshot_works_with_a_split_index() {
            let Some(tmp) = new_repo() else { return };
            sh(tmp.path(), &["config", "core.splitIndex", "true"]);
            sh(tmp.path(), &["update-index", "--split-index"]);
            let shared = fs::read_dir(tmp.path().join(".git"))
                .unwrap()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().starts_with("sharedindex."));
            assert!(shared, "fixture did not produce a split index");
            let repo = discover(tmp.path()).unwrap().unwrap();
            check_snapshot(tmp.path(), &repo);
        }

        #[test]
        fn snapshot_works_in_a_linked_worktree() {
            let Some(tmp) = new_repo() else { return };
            let wt_parent = tempfile::tempdir().unwrap();
            let wt = wt_parent.path().join("wt");
            sh(
                tmp.path(),
                &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()],
            );
            let repo = discover(&wt).unwrap().unwrap();
            assert!(repo.git_dir.ends_with("worktrees/wt"), "{:?}", repo.git_dir);
            assert_eq!(repo.branch.as_deref(), Some("side"));
            check_snapshot(&wt, &repo);
        }

        #[test]
        fn a_subdirectory_tab_snapshots_the_whole_repo() {
            let Some(tmp) = new_repo() else { return };
            fs::create_dir_all(tmp.path().join("sub")).unwrap();
            fs::write(tmp.path().join("a.txt"), "changed\n").unwrap();
            let repo = discover(&tmp.path().join("sub")).unwrap().unwrap();
            let snap = taken(snapshot_tree(&repo, "t").unwrap());
            assert_eq!(blob(tmp.path(), &snap.tree, "a.txt"), "changed");
        }

        #[test]
        fn nested_repos_are_skipped_not_added_as_gitlinks() {
            let Some(tmp) = new_repo() else { return };
            let nested = tmp.path().join("vendor/x");
            fs::create_dir_all(&nested).unwrap();
            sh(&nested, &["init", "-q"]);
            fs::write(nested.join("n.txt"), "n\n").unwrap();
            let repo = discover(tmp.path()).unwrap().unwrap();
            let snap = taken(snapshot_tree(&repo, "t").unwrap());
            assert!(!tree_files(tmp.path(), &snap.tree)
                .iter()
                .any(|f| f.starts_with("vendor")));
            assert!(snap
                .skipped
                .iter()
                .any(|s| s.reason == SkipReason::NestedRepo));
        }

        #[test]
        fn a_held_index_lock_is_busy_not_an_error() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            let mut lock = repo.index.clone().into_os_string();
            lock.push(".lock");
            fs::write(&lock, "").unwrap();
            assert_eq!(snapshot_tree(&repo, "t").unwrap(), SnapshotOutcome::Busy);
        }

        #[test]
        fn a_corrupt_index_copy_is_retried_from_head() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            fs::write(tmp.path().join("a.txt"), "changed\n").unwrap();
            fs::write(&repo.index, b"not an index").unwrap();
            let snap = taken(snapshot_tree(&repo, "t").unwrap());
            assert_eq!(blob(tmp.path(), &snap.tree, "a.txt"), "changed");
            // The user's (broken) index is still theirs to fix.
            assert_eq!(fs::read(&repo.index).unwrap(), b"not an index");
        }

        #[test]
        fn not_a_repository_is_none() {
            if !git_installed() {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(discover(dir.path()).unwrap(), None);
        }

        #[test]
        fn checkpoints_dedupe_chain_and_never_overwrite() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            let head = repo.head.clone().unwrap();

            let CheckpointOutcome::Created(first, _) = take_checkpoint(&repo, 7, "Claude").unwrap()
            else {
                panic!("expected a checkpoint");
            };
            assert_eq!(first.seq, 1);
            assert_eq!(first.refname, "refs/agent-terminal/7/0001");
            assert_eq!(
                sh(tmp.path(), &["rev-parse", &format!("{}^", first.commit)]),
                head
            );

            assert_eq!(
                take_checkpoint(&repo, 7, "Claude").unwrap(),
                CheckpointOutcome::Unchanged
            );

            fs::write(tmp.path().join("a.txt"), "three\n").unwrap();
            let CheckpointOutcome::Created(second, _) =
                take_checkpoint(&repo, 7, "Claude").unwrap()
            else {
                panic!("expected a checkpoint");
            };
            assert_eq!(second.seq, 2);
            assert_eq!(
                sh(tmp.path(), &["rev-parse", &format!("{}^", second.commit)]),
                first.commit
            );
            assert!(create_ref(&repo, &first.refname, &second.commit).is_err());
            // HEAD never moves.
            assert_eq!(sh(tmp.path(), &["rev-parse", "HEAD"]), head);
        }

        #[test]
        fn an_unborn_head_gets_a_parentless_checkpoint() {
            if !git_installed() {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            sh(tmp.path(), &["init", "-q"]);
            fs::write(tmp.path().join("first.txt"), "1\n").unwrap();
            let repo = discover(tmp.path()).unwrap().unwrap();
            assert_eq!(repo.head, None);
            let CheckpointOutcome::Created(cp, _) = take_checkpoint(&repo, 1, "Claude").unwrap()
            else {
                panic!("expected a checkpoint");
            };
            assert_eq!(sh(tmp.path(), &["rev-list", "--count", &cp.commit]), "1");
            assert_eq!(tree_files(tmp.path(), &cp.tree), vec!["first.txt"]);
        }

        #[test]
        fn a_tab_keeps_at_most_the_cap() {
            let Some(tmp) = new_repo() else { return };
            let repo = discover(tmp.path()).unwrap().unwrap();
            for i in 0..4 {
                fs::write(tmp.path().join("a.txt"), format!("{i}\n")).unwrap();
                take_checkpoint_capped(&repo, 3, "Claude", 2).unwrap();
            }
            let entries = list_refs(&repo).unwrap();
            let own = checkpoints_of(&entries, 3);
            let seqs: Vec<u32> = own.iter().map(|(seq, _)| *seq).collect();
            assert_eq!(seqs, vec![3, 4]);
        }

        fn ready(outcome: DiffOutcome) -> TabDiff {
            match outcome {
                DiffOutcome::Ready(diff) => diff,
                other => panic!("expected a diff, got {other:?}"),
            }
        }

        fn paths(diff: &TabDiff) -> Vec<&str> {
            diff.stats.iter().map(|s| s.path.as_str()).collect()
        }

        #[test]
        fn the_copied_index_keeps_the_real_index_time() {
            // Without this, a same-size edit made just after a commit was
            // missed by 29 snapshots in 150 (0 in 150 with it): the copy
            // looked newer than every entry, which switched off git's
            // racy-clean content check. The race itself is timing-dependent,
            // so what is pinned here is the mechanism.
            let tmp = tempfile::tempdir().unwrap();
            let (original, copy) = (tmp.path().join("index"), tmp.path().join("copy"));
            fs::write(&original, "idx").unwrap();
            let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
            fs::File::options()
                .write(true)
                .open(&original)
                .unwrap()
                .set_modified(old)
                .unwrap();
            fs::copy(&original, &copy).unwrap();
            keep_index_mtime(&original, &copy).unwrap();
            assert_eq!(fs::metadata(&copy).unwrap().modified().unwrap(), old);
        }

        #[test]
        fn overlapping_refreshes_of_one_tab_each_see_the_whole_tree() {
            use crate::diff::DiffBase;
            let Some(tmp) = new_repo() else { return };
            fs::write(tmp.path().join("a.txt"), "changed\n").unwrap();
            fs::write(tmp.path().join("new.txt"), "fresh\n").unwrap();
            let dir = tmp.path().to_path_buf();
            let workers: Vec<_> = (0..6)
                .map(|_| {
                    let dir = dir.clone();
                    std::thread::spawn(move || {
                        (0..3)
                            .map(|_| {
                                let diff = ready(
                                    tab_diff(
                                        &dir,
                                        9,
                                        DiffBase::Uncommitted,
                                        &crate::diff::SessionStart::BeforeFirstCheckpoint,
                                    )
                                    .unwrap(),
                                );
                                paths(&diff).join(",")
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            for worker in workers {
                for seen in worker.join().unwrap() {
                    // A clobbered private index shows tracked files deleted.
                    assert_eq!(seen, "a.txt,new.txt");
                }
            }
        }

        #[test]
        fn uncommitted_includes_untracked_files() {
            use crate::diff::DiffBase;
            let Some(tmp) = new_repo() else { return };
            fs::write(tmp.path().join("a.txt"), "two\n").unwrap();
            fs::write(tmp.path().join("new.txt"), "fresh\n").unwrap();
            let diff = ready(
                tab_diff(
                    tmp.path(),
                    1,
                    DiffBase::Uncommitted,
                    &crate::diff::SessionStart::BeforeFirstCheckpoint,
                )
                .unwrap(),
            );
            assert_eq!(paths(&diff), vec!["a.txt", "new.txt"]);
            assert!(diff.text.contains("+fresh"), "{}", diff.text);
            assert!(diff.text.contains("-one"), "{}", diff.text);
            assert!(!diff.too_large);
        }

        #[test]
        fn checkpoint_bases_wait_for_a_checkpoint_then_follow_them() {
            use crate::diff::DiffBase;
            let Some(tmp) = new_repo() else { return };
            let dir = tmp.path();
            assert!(matches!(
                tab_diff(
                    dir,
                    5,
                    DiffBase::LastTurn,
                    &crate::diff::SessionStart::BeforeFirstCheckpoint
                )
                .unwrap(),
                DiffOutcome::Unavailable(_)
            ));

            let repo = discover(dir).unwrap().unwrap();
            fs::write(dir.join("a.txt"), "turn one\n").unwrap();
            take_checkpoint(&repo, 5, "Claude").unwrap();
            fs::write(dir.join("b.txt"), "turn two\n").unwrap();
            take_checkpoint(&repo, 5, "Claude").unwrap();
            fs::write(dir.join("c.txt"), "since\n").unwrap();

            let last = ready(
                tab_diff(
                    dir,
                    5,
                    DiffBase::LastTurn,
                    &crate::diff::SessionStart::BeforeFirstCheckpoint,
                )
                .unwrap(),
            );
            assert_eq!(paths(&last), vec!["b.txt"]);
            let tab = ready(
                tab_diff(
                    dir,
                    5,
                    DiffBase::ThisTab,
                    &crate::diff::SessionStart::BeforeFirstCheckpoint,
                )
                .unwrap(),
            );
            assert_eq!(paths(&tab), vec!["a.txt", "b.txt", "c.txt"]);
            // A thread's session starts at its own baseline (here the first checkpoint's tree):
            // a.txt, changed before it, is left out.
            let first = crate::diff::SessionStart::At(
                checkpoint_commits(&repo, 5).unwrap()[0].commit.clone(),
            );
            let thread = ready(tab_diff(dir, 5, DiffBase::ThisTab, &first).unwrap());
            assert_eq!(paths(&thread), vec!["b.txt", "c.txt"]);
            let stat = session_stat(dir, 5, &first).unwrap().unwrap();
            assert_eq!((stat.files, stat.added, stat.deleted), (2, 2, 0));
            assert_eq!(
                session_stat(dir, 6, &crate::diff::SessionStart::NotStarted).unwrap(),
                None,
                "a session not started has no count"
            );
            // A turn's changes are read from its baseline to the working tree now.
            let base = crate::filediff::latest_commit(&list_refs(&repo).unwrap(), 5).unwrap();
            fs::write(dir.join("d.txt"), "turn three\n").unwrap();
            let changed = changes_since(dir, &base).unwrap().unwrap();
            let names: Vec<_> = changed.iter().map(|s| s.path.as_str()).collect();
            assert_eq!(names, vec!["c.txt", "d.txt"]);
            // Ended when the next began: only what lay between the two recorded states, never
            // the working tree's later edits.
            let first = checkpoint_commits(&repo, 5).unwrap()[0].commit.clone();
            let between = changes_between(dir, &first, &base).unwrap().unwrap();
            let names: Vec<_> = between.iter().map(|s| s.path.as_str()).collect();
            assert!(!names.contains(&"d.txt"), "{names:?}");
            assert_eq!(
                changes_between(dir, &base, &base).unwrap().unwrap(),
                Vec::new()
            );
            // Another tab's checkpoints are not this one's.
            assert!(matches!(
                tab_diff(
                    dir,
                    6,
                    DiffBase::LastTurn,
                    &crate::diff::SessionStart::BeforeFirstCheckpoint
                )
                .unwrap(),
                DiffOutcome::Unavailable(_)
            ));
        }

        #[test]
        fn an_unborn_repo_diffs_against_the_empty_tree() {
            use crate::diff::DiffBase;
            if !git_installed() {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            sh(tmp.path(), &["init", "-q"]);
            fs::write(tmp.path().join("first.txt"), "1\n").unwrap();
            let diff = ready(
                tab_diff(
                    tmp.path(),
                    1,
                    DiffBase::Uncommitted,
                    &crate::diff::SessionStart::BeforeFirstCheckpoint,
                )
                .unwrap(),
            );
            assert_eq!(paths(&diff), vec!["first.txt"]);
        }

        #[test]
        fn a_folder_outside_any_repo_has_no_diff() {
            use crate::diff::DiffBase;
            if !git_installed() {
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            assert_eq!(
                tab_diff(
                    tmp.path(),
                    1,
                    DiffBase::Uncommitted,
                    &crate::diff::SessionStart::BeforeFirstCheckpoint
                )
                .unwrap(),
                DiffOutcome::NotRepo
            );
        }
    }
}
