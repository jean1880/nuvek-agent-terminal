use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::git_calls::Call;
use super::git_probe::{self, Git, Setting};
use super::git_programs::{rebases_plainly, Reach, Variables};
use super::user_keys;

pub(super) const SETTINGS_CAP: u64 = 1 << 20;
const POINTER_CAP: u64 = 4 << 10;
const REPOSITORIES_CAP: usize = 64;
const ENTRIES_CAP: usize = 200_000;
const LINKS_CAP: usize = 40;
const PROJECTS_CAP: usize = 1000;
const WALKERS: usize = 8;
const MODULES_DEPTH: usize = 8;

pub(super) const RISKY_SETTING: &str = "a setting not known to be harmless";
pub(super) const RISKY_HOOK: &str = "a hook the command may run";
pub(super) const RISKY_REMOTE: &str = "a remote not known to be far";
pub(super) const UNKNOWN_CALL: &str = "an option or subcommand not known to be plain";
pub(super) const UNDER_WAY: &str = "an operation under way";
pub(super) const UNTRUSTED_GIT: Unproved = Unproved("a git the system does not own");
pub(super) const MISSING: &str = "a missing folder";
const INCLUDE: &[u8] = b"[include";
const LFS_SETTINGS: &str = ".lfsconfig";
const LFS_REDIRECTED: Unproved = Unproved("a repository that sets up Git LFS itself");

/// Why a repository is not proved harmless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unproved(pub &'static str);

pub(super) type Proof<T> = Result<T, Unproved>;

const LINKED: Unproved = Unproved("a link among a repository's files");
const UNLISTED: Unproved = Unproved("an unreadable folder");
const NO_REPOSITORY: Unproved = Unproved("a link to no repository");

const VARIABLES: &[(&str, &[&str])] = &[
    ("GIT_CONFIG_GLOBAL", &["/dev/null"]),
    ("GIT_CONFIG_SYSTEM", &["/dev/null"]),
    ("GIT_PAGER", &["", "cat"]),
    ("GIT_EDITOR", &["", ":", "true"]),
];

const FREE_VARIABLES: &[&str] = &[
    "GIT_TERMINAL_PROMPT",
    "GIT_OPTIONAL_LOCKS",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_ADVICE",
    "GIT_MERGE_AUTOEDIT",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
];

const SETTINGS: &[&str] = &[
    "core.repositoryformatversion",
    "core.filemode",
    "core.bare",
    "core.worktree",
    "core.logallrefupdates",
    "core.symlinks",
    "core.ignorecase",
    "core.precomposeunicode",
    "core.protecthfs",
    "core.protectntfs",
    "core.longpaths",
    "core.hidedotfiles",
    "core.autocrlf",
    "core.eol",
    "core.safecrlf",
    "core.quotepath",
    "core.abbrev",
    "core.compression",
    "core.trustctime",
    "core.checkstat",
    "core.untrackedcache",
    "core.preloadindex",
    "core.commitgraph",
    "core.multipackindex",
    "core.sparsecheckout",
    "core.sparsecheckoutcone",
    "index.sparse",
    "index.version",
    "index.threads",
    "extensions.worktreeconfig",
    "extensions.objectformat",
    "extensions.compatobjectformat",
    "extensions.refstorage",
    "extensions.relativeworktrees",
    "extensions.preciousobjects",
    "extensions.noop",
    "user.name",
    "user.email",
    "user.useconfigonly",
    "init.defaultbranch",
    "color.ui",
    "push.default",
    "push.autosetupremote",
    "push.followtags",
    "pull.ff",
    "fetch.prune",
    "fetch.prunetags",
    "fetch.parallel",
    "fetch.writecommitgraph",
    "diff.algorithm",
    "diff.renames",
    "diff.renamelimit",
    "diff.mnemonicprefix",
    "diff.noprefix",
    "diff.context",
    "diff.interhunkcontext",
    "diff.indentheuristic",
    "diff.colormoved",
    "diff.colormovedws",
    "diff.wserrorhighlight",
    "diff.statgraphwidth",
    "status.showuntrackedfiles",
    "status.short",
    "status.branch",
    "status.showstash",
    "status.relativepaths",
    "status.aheadbehind",
    "status.renames",
    "log.date",
    "log.decorate",
    "log.abbrevcommit",
    "log.follow",
    "rerere.enabled",
    "rerere.autoupdate",
    "commit.verbose",
    "commit.status",
    "commit.cleanup",
    "column.ui",
    "column.status",
    "column.branch",
    "core.bigfilethreshold",
    "core.whitespace",
    "merge.ff",
    "merge.conflictstyle",
    "merge.renames",
    "merge.renamelimit",
    "merge.directoryrenames",
    "merge.stat",
    "merge.log",
    "merge.autostash",
    "rebase.autostash",
    "rebase.autosquash",
    "gc.auto",
    "maintenance.auto",
    "worktree.guessremote",
    "worktree.userelativepaths",
    "remote.*.fetch",
    "remote.*.push",
    "remote.*.tagopt",
    "remote.*.prune",
    "remote.*.prunetags",
    "remote.*.mirror",
    "remote.*.skipdefaultupdate",
    "remote.*.skipfetchall",
    "remote.*.gh-resolved",
    "branch.*.merge",
    "branch.*.description",
    "branch.*.vscode-merge-base",
    "branch.*.gh-merge-base",
    "branch.autosetupmerge",
    "branch.autosetuprebase",
    "submodule.active",
    "submodule.*.active",
    "submodule.*.branch",
    "submodule.*.ignore",
    "submodule.*.shallow",
    "lfs.repositoryformatversion",
    "lfs.locksverify",
    "lfs.concurrenttransfers",
    "lfs.fetchinclude",
    "lfs.fetchexclude",
    "lfs.*.access",
    "lfs.*.locksverify",
];

const FALSE: &[&str] = &["false", "no", "off", "0"];

const HISTORY: &[&str] = &[
    "log",
    "show",
    "blame",
    "branch",
    "cat-file",
    "ls-tree",
    "merge-base",
    "reflog",
    "remote",
    "rev-list",
    "rev-parse",
    "shortlog",
    "show-ref",
    "tag",
    "worktree",
];

const QUIET: &[&str] = &["status", "diff", "ls-files", "describe", "add", "fetch"];

const QUIET_HOOKS: &[&str] = &["post-index-change", "reference-transaction", "pre-auto-gc"];

const MOVES: &[&str] = &[
    "fetch", "pull", "push", "commit", "checkout", "switch", "reset", "stash",
];

const CHECKS_OUT: &[&str] = &["pull", "checkout", "switch", "reset", "stash", "restore"];

const HALF_DONE: &[&str] = &[
    "sequencer",
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];

/// A repository's folders, and the files it belongs to when it is in use.
struct Repository {
    git_dir: PathBuf,
    common: PathBuf,
    work_tree: Option<PathBuf>,
}

/// What git's settings say beyond being harmless.
#[derive(Default)]
struct Effects {
    fills_in_files: bool,
    submodules_known: bool,
    diffs_submodules: bool,
    pushes_submodules: bool,
}

/// What one check may still read.
struct Budget {
    repositories: usize,
    entries: usize,
}

impl Budget {
    fn repository(&mut self) -> Proof<()> {
        self.repositories = self
            .repositories
            .checked_sub(1)
            .ok_or(Unproved("too many repositories"))?;
        Ok(())
    }

    fn entry(&mut self) -> Proof<()> {
        self.entries = self
            .entries
            .checked_sub(1)
            .ok_or(Unproved("too many files"))?;
        Ok(())
    }
}

/// One check of the repositories a call may use.
struct Check<'a> {
    git: Git<'a>,
    reach: Reach,
    call: &'a Call<'a>,
    budget: Budget,
    users: Vec<UserSetting>,
    addresses: Vec<String>,
}

/// A global or system setting, kept until every folder of the project is known.
#[derive(PartialEq)]
struct UserSetting {
    file: PathBuf,
    key: String,
    value: Option<String>,
}

/// Returns the nearest folder on the way to `path` that exists, with links followed.
fn nearest(path: &Path) -> Proof<PathBuf> {
    let mut parts = path.ancestors();
    loop {
        match resolve(parts.next().unwrap_or(Path::new("/")), true) {
            Err(Unproved(MISSING)) => {}
            found => return found,
        }
    }
}

/// Adds each folder of the projects around `folder`: work trees, git folders and outer projects.
fn add_projects(reach: &mut Reach, folder: &Path) -> Proof<()> {
    reach.add(folder);
    let mut left = vec![nearest(folder)?];
    let (mut seen, mut listed) = (Vec::new(), Vec::new());
    while let Some(folder) = left.pop() {
        if seen.contains(&folder) {
            continue;
        }
        if seen.len() >= PROJECTS_CAP {
            return Err(Unproved("too many repositories"));
        }
        let mut nearer: Option<PathBuf> = None;
        for here in folder.ancestors() {
            let dot = here.join(".git");
            let Some(meta) = there(&dot)? else {
                continue;
            };
            let apart = nearer.as_ref().is_some_and(|dir| !dir.starts_with(here));
            if apart && reach.holds_home(here) {
                continue;
            }
            let git_dir = if meta.is_dir() {
                dot
            } else {
                path_in(&dot, b"gitdir: ")?.ok_or(NO_REPOSITORY)?
            };
            let common =
                path_in(&git_dir.join("commondir"), b"")?.unwrap_or_else(|| git_dir.clone());
            for ours in [here, &git_dir, &common] {
                reach.add(ours);
            }
            let kept_in = git_dir.ancestors().chain(common.ancestors());
            let outer = kept_in.filter(|part| part.file_name().is_some_and(|n| n == ".git"));
            left.extend(outer.filter_map(|dot| dot.parent().map(Path::to_owned)));
            nearer.get_or_insert(git_dir);
            if listed.contains(&common) {
                continue;
            }
            for entry in entries(&common.join("worktrees"))?.into_iter().flatten() {
                let entry = entry.map_err(|_| UNLISTED)?.path();
                let line = read(&entry.join("gitdir"), POINTER_CAP)?.ok_or(NO_REPOSITORY)?;
                let line = line.strip_suffix(b"\n").unwrap_or(&line);
                let dot = entry.join(OsStr::from_bytes(line));
                let linked = dot.parent().ok_or(NO_REPOSITORY)?;
                reach.add(linked);
                left.push(nearest(linked)?);
            }
            listed.push(common);
        }
        seen.push(folder);
    }
    Ok(())
}

/// Proves that no program of a project is `program`, or is found before those a call in `cwd` uses.
pub(super) fn prove_program(
    program: &str,
    cwd: Option<&str>,
    workspace: &Path,
    env: &Variables,
) -> Proof<()> {
    let mut reach = Reach::searching(env, workspace)?;
    for folder in std::iter::once(workspace).chain(cwd.map(Path::new)) {
        add_projects(&mut reach, folder)?;
    }
    reach.judge_path()?;
    reach.judge_program(program)
}

/// Proves that no setting or hook of the repository `argv` uses names a program of the project.
pub(super) fn prove(
    argv: &[String],
    cwd: Option<&str>,
    workspace: &Path,
    env: &Variables,
    own: &Variables,
) -> Result<(), Unproved> {
    if !env.iter().all(|(name, value)| variable_ok(name, value)) {
        return Err(Unproved("a GIT_ variable"));
    }
    let mut reach = Reach::new(env, own, workspace)?;
    let program = reach.git(argv.first().map_or("", String::as_str))?;
    let cwd = cwd.map(Path::new).filter(|c| c.is_absolute());
    for folder in std::iter::once(workspace).chain(cwd) {
        add_projects(&mut reach, folder)?;
    }
    if argv.len() == 2 && argv[1] == "--version" {
        return reach.judge();
    }
    let cwd = cwd.ok_or(Unproved("no working folder"))?;
    let call = Call::read(argv, cwd)?;
    let git = Git::new(program, cwd, env)?;
    add_projects(&mut reach, &call.dir)?;
    let start = nearest(&call.dir)?;
    let mut check = Check {
        git,
        reach,
        call: &call,
        budget: Budget {
            repositories: REPOSITORIES_CAP,
            entries: ENTRIES_CAP,
        },
        users: Vec::new(),
        addresses: Vec::new(),
    };
    for here in start.ancestors() {
        if there(&here.join(".git"))?.is_some() {
            let found = check.repository_at(here, &start)?;
            check.repository(&found, call.remote, true)?;
            break;
        }
        if laid_out(here)? {
            return Err(Unproved("a folder laid out as a repository"));
        }
    }
    check.judge()
}

/// Whether an environment variable leaves git's own behaviour alone.
fn variable_ok(name: &str, value: &str) -> bool {
    !name.starts_with("GIT_")
        || name.starts_with("GIT_PS1_")
        || FREE_VARIABLES.contains(&name)
        || VARIABLES
            .iter()
            .any(|(n, values)| *n == name && values.contains(&value))
}

/// Follows `path` as any process would; without `links`, a link or a missing part is refused.
pub(super) fn resolve(path: &Path, links: bool) -> Proof<PathBuf> {
    let parts = |path: &Path| -> Vec<OsString> {
        let parts = path.components().rev();
        parts.map(|c| c.as_os_str().to_owned()).collect()
    };
    let mut left = parts(path);
    let mut at = PathBuf::from("/");
    let mut followed = 0;
    while let Some(part) = left.pop() {
        if part == ".." {
            at.pop();
        }
        if part == ".." || part == "." {
            continue;
        }
        at.push(part);
        if at == Path::new("/proc") {
            return Err(Unproved("a path that depends on its reader"));
        }
        match there(&at)? {
            Some(meta) if meta.is_symlink() => {
                followed += 1;
                if !links || followed > LINKS_CAP {
                    return Err(LINKED);
                }
                let target = std::fs::read_link(&at).map_err(|_| Unproved("an unreadable link"))?;
                at.pop();
                left.extend(parts(&target));
            }
            Some(_) => {}
            None => return Err(Unproved(MISSING)),
        }
    }
    Ok(at)
}

/// Returns the program `path` leads to when only the system can change it or any part on the way.
pub(super) fn trusted_file(path: &Path) -> Proof<PathBuf> {
    let owned = |at: &Path| {
        let meta = there(at)?.ok_or(UNTRUSTED_GIT)?;
        let safe = meta.uid() == 0 && (meta.is_symlink() || meta.mode() & 0o022 == 0);
        safe.then_some(meta).ok_or(UNTRUSTED_GIT)
    };
    let mut path = path.to_owned();
    for _ in 0..LINKS_CAP {
        let mut link = None;
        for part in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            if owned(part)?.is_symlink() {
                link = Some(part.to_owned());
                break;
            }
        }
        let Some(link) = link else {
            let meta = owned(&path)?;
            let runs = meta.is_file() && meta.mode() & 0o111 != 0;
            return runs.then_some(path).ok_or(UNTRUSTED_GIT);
        };
        let target = std::fs::read_link(&link).map_err(|_| UNTRUSTED_GIT)?;
        let rest = path.strip_prefix(&link).unwrap_or(Path::new(""));
        let whole = link.parent().unwrap_or(Path::new("/")).join(target);
        path = if rest.as_os_str().is_empty() {
            whole
        } else {
            whole.join(rest)
        };
    }
    Err(UNTRUSTED_GIT)
}

/// Returns what is at `path` itself, or `None` when nothing is.
pub(super) fn there(path: &Path) -> Proof<Option<Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(_) => Err(Unproved("an unreadable path")),
    }
}

/// Reads a regular file of at most `cap` bytes that is no link, or `None` when nothing is there.
pub(super) fn read(path: &Path, cap: u64) -> Proof<Option<Vec<u8>>> {
    let unreadable = Unproved("an unreadable file");
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable),
    };
    let meta = file.metadata().map_err(|_| unreadable)?;
    if !meta.is_file() || meta.len() > cap {
        return Err(unreadable);
    }
    let mut data = Vec::new();
    file.take(cap + 1)
        .read_to_end(&mut data)
        .map_err(|_| unreadable)?;
    if data.len() as u64 > cap {
        return Err(unreadable);
    }
    Ok(Some(data))
}

/// Reads a one-line file that names a path relative to its own folder.
pub(super) fn path_in(file: &Path, prefix: &[u8]) -> Proof<Option<PathBuf>> {
    let Some(data) = read(file, POINTER_CAP)? else {
        return Ok(None);
    };
    let line = data
        .strip_prefix(prefix)
        .map(|l| l.strip_suffix(b"\n").unwrap_or(l))
        .filter(|l| !l.is_empty() && !l.contains(&b'\n') && !l.contains(&b'\r'))
        .ok_or(Unproved("an unreadable link to a repository"))?;
    let base = file.parent().unwrap_or(Path::new("/"));
    resolve(&base.join(OsStr::from_bytes(line)), true).map(Some)
}

/// Whether git may take `folder` itself for a repository.
fn laid_out(folder: &Path) -> Proof<bool> {
    let has = |name: &str| Ok(there(&folder.join(name))?.is_some());
    Ok(has("HEAD")? && (has("commondir")? || (has("objects")? && has("refs")?)))
}

/// Lists `folder`, or returns `None` when it is missing; anything but a real folder is refused.
fn entries(folder: &Path) -> Proof<Option<std::fs::ReadDir>> {
    match there(folder)? {
        None => Ok(None),
        Some(meta) if meta.is_dir() => std::fs::read_dir(folder).map(Some).map_err(|_| UNLISTED),
        Some(_) => Err(Unproved("something other than a folder")),
    }
}

/// Refuses a settings file that is missing, too large, or takes in another one.
fn check_settings_file(file: &Path, needed: bool) -> Proof<()> {
    let Some(data) = read(file, SETTINGS_CAP)? else {
        return if needed {
            Err(Unproved("no settings file"))
        } else {
            Ok(())
        };
    };
    let takes_in = data
        .windows(INCLUDE.len())
        .any(|part| part.eq_ignore_ascii_case(INCLUDE));
    if takes_in {
        return Err(Unproved(RISKY_SETTING));
    }
    Ok(())
}

/// Refuses a repository that borrows objects, whose lender a transfer would start git in.
fn check_lenders(common: &Path) -> Proof<()> {
    let lenders = read(&common.join("objects/info/alternates"), POINTER_CAP)?;
    if lenders.is_some_and(|text| !text.is_empty()) {
        return Err(Unproved("a repository that borrows from another"));
    }
    Ok(())
}

impl Check<'_> {
    /// Returns the repository whose `.git` is in `folder`, once git run in `from` agrees.
    fn repository_at(&mut self, folder: &Path, from: &Path) -> Proof<Repository> {
        self.budget.repository()?;
        let none = NO_REPOSITORY;
        let dot = folder.join(".git");
        let own = there(&dot)?.is_some_and(|m| m.is_dir());
        let git_dir = if own {
            dot.clone()
        } else {
            path_in(&dot, b"gitdir: ")?.ok_or(none)?
        };
        self.check_files(&git_dir)?;
        let common = path_in(&git_dir.join("commondir"), b"")?.unwrap_or_else(|| git_dir.clone());
        if common != git_dir {
            self.check_files(&common)?;
        }
        check_settings_file(&common.join("config"), true)?;
        check_settings_file(&git_dir.join("config.worktree"), false)?;
        let told = self.git.told(
            from,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
                "--show-toplevel",
            ],
        )?;
        let told: Vec<_> = told
            .strip_suffix(b"\n")
            .unwrap_or_default()
            .split(|b| *b == b'\n')
            .map(|line| std::fs::canonicalize(OsStr::from_bytes(line)).ok())
            .collect();
        let expected = [&git_dir, &common, folder].map(|path| std::fs::canonicalize(path).ok());
        if told != expected || expected.contains(&None) {
            return Err(Unproved("a repository git does not use"));
        }
        if common != git_dir {
            let kept = git_dir.parent() == Some(common.join("worktrees").as_path());
            if own || !kept || path_in(&git_dir.join("gitdir"), b"")? != Some(dot) {
                return Err(none);
            }
        }
        add_projects(&mut self.reach, folder)?;
        Ok(Repository {
            git_dir,
            common,
            work_tree: Some(folder.to_owned()),
        })
    }

    /// Checks one repository for a call that names `remote`, or leaves the choice to git.
    fn repository(&mut self, repo: &Repository, remote: Option<&str>, inner: bool) -> Proof<()> {
        let sub = self.call.sub;
        let moves = MOVES.contains(&sub);
        for name in HALF_DONE.iter().filter(|_| moves) {
            if there(&repo.git_dir.join(name))?.is_some() {
                return Err(Unproved(UNDER_WAY));
            }
        }
        let effects = self.check_settings(repo, remote)?;
        for legacy in ["remotes", "branches"] {
            if entries(&repo.common.join(legacy))?.is_some_and(|mut found| found.next().is_some()) {
                return Err(Unproved("a remote kept outside the settings"));
            }
        }
        if self.call.transfers() {
            check_lenders(&repo.common)?;
        }
        self.check_hooks(&repo.common.join("hooks"))?;
        let deep = effects.diffs_submodules
            || CHECKS_OUT.contains(&sub)
            || (sub == "fetch" && effects.submodules_known)
            || (sub == "push" && effects.pushes_submodules);
        if moves || deep {
            self.check_modules(&repo.git_dir.join("modules"), MODULES_DEPTH)?;
            if repo.common != repo.git_dir {
                self.check_modules(&repo.common.join("modules"), MODULES_DEPTH)?;
            }
        }
        let redirects = effects.fills_in_files && CHECKS_OUT.contains(&sub);
        if let Some(folder) = repo.work_tree.as_ref().filter(|_| redirects) {
            let tracked = ["ls-files", "-z", "--", LFS_SETTINGS];
            if there(&folder.join(LFS_SETTINGS))?.is_some()
                || !self.git.told(folder, &tracked)?.is_empty()
            {
                return Err(LFS_REDIRECTED);
            }
        }
        let Some(work_tree) = repo.work_tree.as_deref().filter(|_| inner) else {
            return Ok(());
        };
        let below = if deep {
            repositories_below(work_tree, &mut self.budget, || self.git.in_time())?
        } else {
            Vec::new()
        };
        for folder in &below {
            let found = self.repository_at(folder, folder)?;
            self.repository(&found, None, false)?;
        }
        if HISTORY.contains(&sub) || there(&repo.git_dir.join("index"))?.is_none() {
            return Ok(());
        }
        let list = self.git.told(work_tree, &["ls-files", "-s", "-z"])?;
        for path in git_probe::gitlinks(&list)? {
            if path.starts_with(b"/") || path.split(|b| *b == b'/').any(|part| part == b"..") {
                return Err(Unproved("a submodule outside its repository"));
            }
            let folder = match resolve(&work_tree.join(OsStr::from_bytes(path)), false) {
                Ok(folder) if there(&folder.join(".git"))?.is_some() => folder,
                Ok(_) | Err(Unproved(MISSING)) => {
                    self.budget.repository()?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if below.contains(&folder) {
                continue;
            }
            let found = self.repository_at(&folder, &folder)?;
            self.repository(&found, None, true)?;
        }
        Ok(())
    }

    /// Checks the settings git reads for `repo` and the remotes a transfer may reach.
    fn check_settings(&mut self, repo: &Repository, remote: Option<&str>) -> Proof<Effects> {
        let mut words = vec!["config", "--list", "--show-scope", "--show-origin", "-z"];
        let file = repo.common.join("config");
        let list = match &repo.work_tree {
            Some(folder) => {
                words.push("--includes");
                self.git.told(folder, &words)?
            }
            None => {
                if there(&repo.git_dir.join("config.worktree"))?.is_some() {
                    return Err(Unproved("a kept submodule with settings of its own"));
                }
                let file = file.to_str().ok_or(Unproved("an unreadable path"))?;
                words.extend(["--file", file]);
                self.git.told(Path::new("/"), &words)?
            }
        };
        let mut effects = Effects::default();
        let (mut own_settings, mut placed) = (false, false);
        let settings = git_probe::settings(&list)?;
        for setting in settings.iter().filter(|s| !s.asked_with()) {
            if may_fetch(setting) {
                return Err(risky(setting));
            }
            let file = setting.file.filter(|file| file.is_absolute());
            let users = file.filter(|_| matches!(setting.scope, "global" | "system"));
            if let Some(file) = users {
                let kept = UserSetting {
                    file: file.to_owned(),
                    key: setting.key.to_owned(),
                    value: setting.value.map(str::to_owned),
                };
                if !self.users.contains(&kept) {
                    self.users.push(kept);
                }
            } else if !setting_ok(setting) {
                return Err(risky(setting));
            }
            let own = users.is_none();
            own_settings |= own;
            placed |= own && setting.key == "core.worktree";
            let value = setting.value.unwrap_or("true");
            let on = !FALSE.contains(&value.to_ascii_lowercase().as_str());
            match setting.parts() {
                ("filter", Some(_), "smudge" | "process") => {
                    effects.fills_in_files |= value.contains("lfs");
                }
                ("submodule", Some(_), _) | ("submodule", None, "active") => {
                    effects.submodules_known = true;
                }
                ("submodule", None, "recurse") => effects.pushes_submodules |= on,
                ("push", None, "recursesubmodules") => effects.pushes_submodules |= on,
                ("diff", None, "submodule") => effects.diffs_submodules |= value != "short",
                ("status", None, "submodulesummary") => effects.diffs_submodules |= on,
                _ => {}
            }
        }
        if !own_settings {
            return Err(Unproved("a repository without settings"));
        }
        let lent = repo.work_tree.as_ref().is_some_and(|folder| {
            repo.common == repo.git_dir && repo.git_dir != folder.join(".git")
        });
        if lent && !placed {
            return Err(Unproved("a repository kept for another folder"));
        }
        if self.call.transfers() {
            self.check_remotes(repo, remote, &settings)?;
        }
        Ok(effects)
    }

    /// Judges every program and file the user's setup names, once every project folder is known.
    fn judge(&self) -> Proof<()> {
        self.reach.judge()?;
        for kept in &self.users {
            let setting = Setting {
                scope: "global",
                file: Some(&kept.file),
                key: &kept.key,
                value: kept.value.as_deref(),
            };
            let ok = if self.reach.inside(&kept.file) {
                setting_ok(&setting)
            } else {
                self.reach.setting_ok(&setting, self.call.sub)
            };
            if !ok {
                return Err(risky(&setting));
            }
        }
        if !self.addresses.iter().all(|address| self.leads_far(address)) {
            return Err(Unproved(RISKY_REMOTE));
        }
        Ok(())
    }

    /// Whether an address, and each one the user's settings may make of it, is far.
    fn leads_far(&self, address: &str) -> bool {
        let rewrites = self.users.iter().filter_map(|kept| {
            let base = kept.key.strip_prefix("url.")?;
            let base = base
                .strip_suffix(".insteadof")
                .or_else(|| base.strip_suffix(".pushinsteadof"))?;
            let rest = address.strip_prefix(kept.value.as_deref()?)?;
            Some(format!("{base}{rest}"))
        });
        std::iter::once(address.to_owned())
            .chain(rewrites)
            .all(|address| is_far(&address))
    }

    /// Checks that a transfer reaches only remotes git knows by name, each of them far.
    fn check_remotes(
        &mut self,
        repo: &Repository,
        remote: Option<&str>,
        settings: &[Setting],
    ) -> Proof<()> {
        let branch = match (&repo.work_tree, remote) {
            (Some(folder), None) => {
                let head = self.git.ask(folder, &["symbolic-ref", "-q", "HEAD"])?;
                let head = match head.code {
                    Some(0) => String::from_utf8(head.out).ok(),
                    Some(1) if head.out.is_empty() => Some(String::new()),
                    _ => None,
                };
                Some(head.ok_or(Unproved("a branch that cannot be read"))?)
            }
            _ => None,
        };
        let branch = branch.map(|b| {
            let name = b.trim_end_matches('\n');
            name.strip_prefix("refs/heads/")
                .unwrap_or_default()
                .to_owned()
        });
        let mut remotes: HashMap<&str, usize> = HashMap::new();
        let mut wanted: Vec<&str> = remote.into_iter().collect();
        let mut tracked = false;
        for setting in settings {
            let value = setting.value.unwrap_or_default();
            match setting.parts() {
                ("remote", Some(name), key) if !name.starts_with('/') => {
                    let addresses = remotes.entry(name).or_default();
                    if !matches!(key, "url" | "pushurl") {
                        continue;
                    }
                    self.addresses.push(value.to_owned());
                    *addresses += usize::from(key == "url");
                }
                ("submodule", Some(_), "url") => {
                    self.addresses.push(value.to_owned());
                }
                ("remote", None, "pushdefault") if remote.is_none() => wanted.push(value),
                ("branch", Some(name), key @ ("remote" | "pushremote")) => {
                    let current = branch.as_ref().is_none_or(|b| b == name);
                    if remote.is_none() && current {
                        tracked |= key == "remote";
                        wanted.push(value);
                    }
                }
                _ => {}
            }
        }
        let picked =
            remote.is_some() || tracked || remotes.len() == 1 || remotes.contains_key("origin");
        let known = remotes.values().all(|addresses| *addresses > 0)
            && wanted.iter().all(|name| remotes.contains_key(name));
        if picked && known {
            Ok(())
        } else {
            Err(Unproved(RISKY_REMOTE))
        }
    }

    /// Checks the repositories kept for submodules at most `depth` folders below `folder`.
    fn check_modules(&mut self, folder: &Path, depth: usize) -> Proof<()> {
        let mut found = Vec::new();
        for entry in entries(folder)?.into_iter().flatten() {
            self.budget.entry()?;
            self.git.in_time()?;
            found.push(entry.map_err(|_| UNLISTED)?.path());
        }
        for path in found {
            let depth = depth
                .checked_sub(1)
                .ok_or(Unproved("modules nested too deep"))?;
            if there(&path.join("HEAD"))?.is_some() {
                let git_dir = resolve(&path, false)?;
                for pointer in ["commondir", "gitdir"] {
                    if there(&git_dir.join(pointer))?.is_some() {
                        return Err(Unproved("a kept submodule that leads elsewhere"));
                    }
                }
                self.budget.repository()?;
                self.reach.add(&git_dir);
                self.check_files(&git_dir)?;
                check_settings_file(&git_dir.join("config"), true)?;
                let kept = Repository {
                    common: git_dir.clone(),
                    git_dir,
                    work_tree: None,
                };
                self.repository(&kept, None, false)?;
            } else {
                self.check_modules(&path, depth)?;
            }
        }
        Ok(())
    }

    /// Checks that the call can fire no hook in `folder`.
    fn check_hooks(&mut self, folder: &Path) -> Proof<()> {
        let sub = self.call.sub;
        let quiet = QUIET.contains(&sub) || HISTORY.contains(&sub);
        for entry in entries(folder)?.into_iter().flatten() {
            self.budget.entry()?;
            self.git.in_time()?;
            let entry = entry.map_err(|_| UNLISTED)?;
            let name = entry.file_name();
            let fires = if quiet {
                QUIET_HOOKS.iter().any(|hook| name == *hook)
            } else {
                !name.as_bytes().ends_with(b".sample")
            };
            let runs = |m: Metadata| {
                m.is_symlink() || (m.is_file() && m.permissions().mode() & 0o111 != 0)
            };
            if fires && there(&entry.path())?.is_some_and(runs) {
                return Err(Unproved(RISKY_HOOK));
            }
        }
        Ok(())
    }

    /// Checks that nothing git writes in `git_dir` is a link to, or shared with, another file.
    fn check_files(&mut self, git_dir: &Path) -> Proof<()> {
        let mut left = vec![(git_dir.to_owned(), true)];
        let (objects, hooks) = (git_dir.join("objects"), git_dir.join("hooks"));
        let worktrees = git_dir.join("worktrees");
        while let Some((folder, rewritten)) = left.pop() {
            let top = folder == git_dir;
            let apart = folder.starts_with(&hooks);
            for entry in entries(&folder)?.ok_or(Unproved(MISSING))? {
                self.budget.entry()?;
                self.git.in_time()?;
                let entry = entry.map_err(|_| UNLISTED)?;
                let (kind, name) = (entry.file_type().map_err(|_| UNLISTED)?, entry.file_name());
                if apart && !kind.is_dir() {
                    continue;
                }
                if kind.is_symlink() {
                    return Err(LINKED);
                }
                if kind.is_dir() {
                    let kept = folder.parent() == Some(worktrees.as_path());
                    if name == "modules" && (top || kept) {
                        continue;
                    }
                    if laid_out(&entry.path())? {
                        let leads = path_in(&entry.path().join("commondir"), b"")?;
                        if folder != worktrees || leads.as_deref() != Some(git_dir) {
                            return Err(NO_REPOSITORY);
                        }
                    }
                    if !(folder == objects && name.len() == 2) {
                        let data = top && (name == "objects" || name == "lfs");
                        left.push((entry.path(), rewritten && !data));
                    }
                } else if !kind.is_socket() {
                    let meta = there(&entry.path())?;
                    let shared = |m: Metadata| !m.is_file() || (rewritten && m.nlink() > 1);
                    if (rewritten || !kind.is_file()) && meta.is_some_and(shared) {
                        return Err(LINKED);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Looks into every folder once, several at the same time, and stops at the first refusal.
fn look_into<T: Send>(
    folders: &[PathBuf],
    look: impl Fn(&Path) -> Proof<T> + Sync,
) -> Proof<Vec<T>> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut seen = Vec::new();
        while let Some(folder) = folders.get(next.fetch_add(1, Ordering::Relaxed)) {
            let looked = look(folder);
            if looked.is_err() {
                next.store(folders.len(), Ordering::Relaxed);
            }
            seen.push(looked?);
        }
        Ok(seen)
    };
    std::thread::scope(|scope| {
        let helpers: Vec<_> = (1..WALKERS.min(folders.len()))
            .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        let own = work();
        let others: Vec<_> = helpers.into_iter().map(|helper| helper.join()).collect();
        let mut seen = own?;
        for other in others {
            seen.extend(other.map_err(|_| UNLISTED)??);
        }
        Ok(seen)
    })
}

/// Lists the folders below `work_tree` that hold a `.git`, at any depth.
fn repositories_below(
    work_tree: &Path,
    budget: &mut Budget,
    in_time: impl Fn() -> Proof<()> + Sync,
) -> Proof<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut level = vec![work_tree.to_owned()];
    while !level.is_empty() {
        level.iter().try_for_each(|_| budget.entry())?;
        let looked = look_into(&level, |folder| {
            in_time()?;
            let (mut holds_git, mut inner) = (false, Vec::new());
            for entry in entries(folder)?.into_iter().flatten() {
                in_time()?;
                let entry = entry.map_err(|_| UNLISTED)?;
                if entry.file_name().eq_ignore_ascii_case(".git") {
                    holds_git = true;
                } else if entry.file_type().map_err(|_| UNLISTED)?.is_dir() {
                    inner.push(entry.path());
                }
            }
            Ok((
                (holds_git && folder != work_tree).then(|| folder.to_owned()),
                inner,
            ))
        })?;
        let (repositories, inner): (Vec<_>, Vec<_>) = looked.into_iter().unzip();
        found.extend(repositories.into_iter().flatten());
        level = inner.into_iter().flatten().collect();
    }
    Ok(found)
}

/// Refuses a setting and logs its key.
fn risky(setting: &Setting) -> Unproved {
    let key = user_keys::shown(setting);
    tracing::info!(key, "a setting makes git ask each time");
    Unproved(RISKY_SETTING)
}

/// Whether a setting has git fetch a missing object from a remote, whatever its value.
fn may_fetch(setting: &Setting) -> bool {
    matches!(
        setting.parts(),
        ("remote", Some(_), "promisor" | "partialclonefilter") | ("extensions", _, "partialclone")
    )
}

/// Whether a setting is one that can start no program.
fn setting_ok(setting: &Setting) -> bool {
    let (section, subsection, name) = setting.parts();
    let key = match subsection {
        Some(_) => format!("{section}.*.{name}"),
        None => format!("{section}.{name}"),
    };
    if SETTINGS.contains(&key.as_str()) {
        return true;
    }
    if matches!(key.as_str(), "pull.rebase" | "branch.*.rebase") {
        return rebases_plainly(setting.value.unwrap_or("true"));
    }
    let Some(value) = setting.value else {
        return false;
    };
    match key.as_str() {
        "core.fsmonitor" | "commit.gpgsign" | "tag.gpgsign" | "push.gpgsign"
        | "log.showsignature" => FALSE.contains(&value.to_ascii_lowercase().as_str()),
        "submodule.*.update" => matches!(value, "checkout" | "rebase" | "merge" | "none"),
        "remote.*.url"
        | "remote.*.pushurl"
        | "submodule.*.url"
        | "remote.pushdefault"
        | "branch.*.remote"
        | "branch.*.pushremote" => !value.contains("::"),
        _ => false,
    }
}

/// Whether an address is written out as one on another machine, over https or ssh.
fn is_far(address: &str) -> bool {
    let bare = address.contains("://")
        || address
            .split_once(':')
            .is_some_and(|(_, rest)| !rest.is_empty());
    bare && !address.contains("::") && starts_far(address)
}

/// Whether the start of an address leads to another machine over https or ssh.
pub(super) fn starts_far(address: &str) -> bool {
    let (host, rest) = match address.split_once("://") {
        Some(("https" | "ssh", rest)) => (rest, rest),
        Some(_) => return false,
        None => match address.split_once(':') {
            Some((host, rest)) if !host.contains('/') && !rest.starts_with(':') => (host, rest),
            _ => return false,
        },
    };
    !host.is_empty() && !host.starts_with(['-', '/']) && !rest.starts_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One check looks at no more than its budget.
    #[test]
    fn one_budget_covers_every_file_of_a_check() {
        let mut budget = Budget {
            repositories: 1,
            entries: 1,
        };
        assert!(budget.repository().is_ok() && budget.repository().is_err());
        assert!(budget.entry().is_ok() && budget.entry().is_err());
    }

    /// A walk counts folders, never the files in them, finds every repository, and obeys its time.
    #[test]
    fn a_walk_counts_folders_and_not_their_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        for folder in 0..21 {
            let folder = root.join(format!("target/{folder}"));
            std::fs::create_dir_all(&folder).expect("folder");
            for file in 0..100 {
                std::fs::File::create(folder.join(file.to_string())).expect("file");
            }
        }
        for repository in ["target/3/deep/.GIT", ".git/inner/.git"] {
            std::fs::create_dir_all(root.join(repository)).expect("repository");
        }
        let walk = |entries: usize, in_time: fn() -> Proof<()>| {
            let mut budget = Budget {
                repositories: 0,
                entries,
            };
            repositories_below(root, &mut budget, in_time)
        };
        assert_eq!(walk(24, || Ok(())), Ok(vec![root.join("target/3/deep")]));
        assert!(walk(23, || Ok(())).is_err());
        assert!(walk(24, || Err(UNLISTED)).is_err());
    }

    /// Several folders are looked into at the same time, so one slow folder does not hold up the rest.
    #[test]
    fn several_folders_are_looked_into_at_once() {
        let folders = [PathBuf::from("a"), PathBuf::from("b")];
        let inside = AtomicUsize::new(0);
        let start = std::time::Instant::now();
        let met = look_into(&folders, |_| {
            inside.fetch_add(1, Ordering::SeqCst);
            while inside.load(Ordering::SeqCst) < 2 {
                if start.elapsed().as_secs() > 20 {
                    return Err(UNLISTED);
                }
                std::thread::yield_now();
            }
            Ok(())
        });
        assert_eq!(met.map(|met| met.len()), Ok(2));
        let refused = look_into(&folders, |_| Err::<(), _>(UNLISTED));
        assert!(refused.is_err());
    }

    /// A helper that panics refuses the search, even when another folder was refused first.
    #[test]
    fn a_panic_beside_a_refusal_is_a_refusal() {
        let folders = [PathBuf::from("a"), PathBuf::from("b")];
        let (here, inside) = (std::thread::current().id(), AtomicUsize::new(0));
        let refused = look_into(&folders, |_| {
            inside.fetch_add(1, Ordering::SeqCst);
            while inside.load(Ordering::SeqCst) < 2 {
                std::thread::yield_now();
            }
            assert_eq!(std::thread::current().id(), here, "a helper");
            Err::<(), _>(UNLISTED)
        });
        assert!(refused.is_err());
    }

    /// Only an https, ssh or scp-style address is far.
    #[test]
    fn only_a_written_out_address_is_far() {
        for far in [
            "https://example.com/a.git",
            "ssh://git@example.com:22/a",
            "git@example.com:a/b.git",
            "example.com:a",
        ] {
            assert!(is_far(far), "{far}");
        }
        for near in [
            "ext::sh -c x",
            "foo::https://example.com",
            "foo://example.com",
            "git://example.com/a",
            "-oProxyCommand=x",
            "-oProxyCommand=x:a",
            "ssh://-oProxyCommand=x/a",
            "file:///srv/a",
            "https:///srv/a",
            "/srv/a.git",
            "../a",
            "./a:b",
            "a",
            ":a",
            "",
            "gh:",
            "gh::x",
            "https://a::b",
            "file:///x",
        ] {
            assert!(!is_far(near), "{near}");
        }
    }
}
