use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::git_calls::Call;
use super::git_probe::{self, Git, Setting};

const SETTINGS_CAP: u64 = 1 << 20;
const POINTER_CAP: u64 = 4 << 10;
const REPOSITORIES_CAP: usize = 64;
const ENTRIES_CAP: usize = 200_000;
const LINKS_CAP: usize = 40;
const MODULES_DEPTH: usize = 8;

pub(super) const RISKY_SETTING: &str = "a setting not known to be harmless";
pub(super) const RISKY_HOOK: &str = "a hook the command may run";
pub(super) const RISKY_REMOTE: &str = "a remote not known to be far";
pub(super) const UNKNOWN_CALL: &str = "an option or subcommand not known to be plain";
pub(super) const UNDER_WAY: &str = "an operation under way";
const MISSING: &str = "a missing folder";
const INCLUDE: &[u8] = b"[include";

/// Why a repository is not proved harmless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unproved(pub &'static str);

pub(super) type Proof<T> = Result<T, Unproved>;

const LINKED: Unproved = Unproved("a link among a repository's files");
const UNLISTED: Unproved = Unproved("an unreadable folder");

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
    "pull.rebase",
    "pull.ff",
    "fetch.prune",
    "fetch.prunetags",
    "merge.ff",
    "merge.conflictstyle",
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
    "branch.*.rebase",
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
    hooks: Option<PathBuf>,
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
    call: &'a Call<'a>,
    budget: Budget,
}

/// Proves that no setting or hook of the repository `argv` uses names a program.
pub(super) fn prove(
    argv: &[String],
    cwd: Option<&str>,
    workspace: &Path,
    env: &[(String, String)],
) -> Result<(), Unproved> {
    if !env.iter().all(|(name, value)| variable_ok(name, value)) {
        return Err(Unproved("a GIT_ variable"));
    }
    if argv.len() == 2 && argv[1] == "--version" {
        return Ok(());
    }
    let cwd = cwd.map(Path::new).filter(|c| c.is_absolute());
    let call = Call::read(argv, cwd.ok_or(Unproved("no working folder"))?)?;
    let start = resolve(&call.dir, true)?;
    for here in start.ancestors() {
        if there(&here.join(".git"))?.is_some() {
            let mut check = Check {
                git: Git::find(&argv[0], &start, workspace, env)?,
                call: &call,
                budget: Budget {
                    repositories: REPOSITORIES_CAP,
                    entries: ENTRIES_CAP,
                },
            };
            let found = check.repository_at(here, &start)?;
            return check.repository(&found, call.remote, true);
        }
        if laid_out(here)? {
            return Err(Unproved("a folder laid out as a repository"));
        }
    }
    Ok(())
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
            None if links => {
                at.pop();
                return Ok(at);
            }
            None => return Err(Unproved(MISSING)),
        }
    }
    Ok(at)
}

/// Returns what is at `path` itself, or `None` when nothing is.
fn there(path: &Path) -> Proof<Option<Metadata>> {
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
fn path_in(file: &Path, prefix: &[u8]) -> Proof<Option<PathBuf>> {
    let Some(data) = read(file, POINTER_CAP)? else {
        return Ok(None);
    };
    let line = data
        .strip_prefix(prefix)
        .map(|l| l.strip_suffix(b"\n").unwrap_or(l))
        .filter(|l| !l.is_empty() && !l.contains(&b'\n') && !l.contains(&b'\r'))
        .ok_or(Unproved("an unreadable link to a repository"))?;
    let base = file.parent().unwrap_or(Path::new("/"));
    resolve(&base.join(OsStr::from_bytes(line)), false).map(Some)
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

impl Check<'_> {
    /// Returns the repository whose `.git` is in `folder`, once git run in `from` agrees.
    fn repository_at(&mut self, folder: &Path, from: &Path) -> Proof<Repository> {
        self.budget.repository()?;
        let none = Unproved("a link to no repository");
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
        self.check_hooks(&repo.common.join("hooks"))?;
        if let Some(folder) = &effects.hooks {
            self.check_hooks(folder)?;
        }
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
        let Some(work_tree) = repo.work_tree.as_deref().filter(|_| inner) else {
            return Ok(());
        };
        if deep {
            for folder in self.repositories_below(work_tree)? {
                let found = self.repository_at(&folder, &folder)?;
                self.repository(&found, None, false)?;
            }
            return Ok(());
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
            let within = |folder: &PathBuf| {
                let file = setting.file.filter(|file| file.is_absolute());
                let file = file.and_then(|file| std::fs::canonicalize(file).ok());
                file.is_none_or(|file| file.starts_with(folder))
            };
            let own = !matches!(setting.scope, "global" | "system")
                || repo.work_tree.as_ref().is_some_and(within);
            if own && !setting_ok(setting) {
                return Err(Unproved(RISKY_SETTING));
            }
            own_settings |= own;
            placed |= own && setting.key == "core.worktree";
            let value = setting.value.unwrap_or("true");
            let on = !FALSE.contains(&value.to_ascii_lowercase().as_str());
            match setting.parts() {
                ("submodule", Some(_), _) | ("submodule", None, "active") => {
                    effects.submodules_known = true;
                }
                ("submodule", None, "recurse") => effects.pushes_submodules |= on,
                ("push", None, "recursesubmodules") => effects.pushes_submodules |= on,
                ("diff", None, "submodule") => effects.diffs_submodules |= value != "short",
                ("status", None, "submodulesummary") => effects.diffs_submodules |= on,
                ("core", None, "hookspath") => {
                    let top = repo.work_tree.as_deref().unwrap_or(&repo.git_dir);
                    let folder = top.join(value);
                    let ours = folder.starts_with(top) || folder.starts_with(&repo.common);
                    effects.hooks = (ours && !value.starts_with('~')).then_some(folder);
                }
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
                    if !is_far(value) {
                        return Err(Unproved(RISKY_REMOTE));
                    }
                    *addresses += usize::from(key == "url");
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
            found.push(entry.map_err(|_| UNLISTED)?.path());
        }
        for path in found {
            let depth = depth
                .checked_sub(1)
                .ok_or(Unproved("modules nested too deep"))?;
            if there(&path.join("HEAD"))?.is_some() {
                let git_dir = resolve(&path, false)?;
                self.budget.repository()?;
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
        while let Some((folder, rewritten)) = left.pop() {
            self.git.in_time()?;
            let top = folder == git_dir;
            let objects = folder.parent() == Some(git_dir) && folder.ends_with("objects");
            for entry in entries(&folder)?.ok_or(Unproved(MISSING))? {
                self.budget.entry()?;
                let entry = entry.map_err(|_| UNLISTED)?;
                let (kind, name) = (entry.file_type().map_err(|_| UNLISTED)?, entry.file_name());
                if kind.is_symlink() {
                    return Err(LINKED);
                }
                if kind.is_dir() {
                    let apart = top && (name == "hooks" || name == "modules");
                    if !apart && !(objects && name.len() == 2) {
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

    /// Lists the folders below `work_tree` that hold a `.git`, at any depth.
    fn repositories_below(&mut self, work_tree: &Path) -> Proof<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut left = vec![work_tree.to_owned()];
        while let Some(folder) = left.pop() {
            self.git.in_time()?;
            let list = match std::fs::read_dir(&folder) {
                Ok(list) => list,
                Err(e) if matches!(e.kind(), ErrorKind::PermissionDenied | ErrorKind::NotFound) => {
                    continue;
                }
                Err(_) => return Err(UNLISTED),
            };
            for entry in list {
                self.budget.entry()?;
                let entry = entry.map_err(|_| UNLISTED)?;
                if entry.file_name().eq_ignore_ascii_case(".git") {
                    if folder != work_tree {
                        found.push(folder.clone());
                    }
                } else if entry.file_type().map_err(|_| UNLISTED)?.is_dir() {
                    left.push(entry.path());
                }
            }
        }
        Ok(found)
    }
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
    let Some(value) = setting.value else {
        return false;
    };
    match key.as_str() {
        "core.fsmonitor" => FALSE.contains(&value.to_ascii_lowercase().as_str()),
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

/// Whether an address is written as one on another machine, over https or ssh.
fn is_far(address: &str) -> bool {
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
        ] {
            assert!(!is_far(near), "{near}");
        }
    }
}
