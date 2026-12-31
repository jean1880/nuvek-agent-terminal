use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const BYTES_CAP: u64 = 32 << 20;
const POINTER_CAP: u64 = 4 << 10;
const REPOSITORIES_CAP: usize = 64;
const ENTRIES_CAP: usize = 4_000;
const LINKS_CAP: usize = 40;

pub(super) const RISKY_SETTING: &str = "a setting not known to be harmless";
pub(super) const RISKY_HOOK: &str = "a hook the command may run";
pub(super) const RISKY_REMOTE: &str = "a remote not known to be far";
pub(super) const UNKNOWN_CALL: &str = "an option or subcommand not known to be plain";
const MISSING: &str = "a missing folder";

/// Why a repository is not proved harmless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unproved(pub &'static str);

type Proof<T> = Result<T, Unproved>;

const FLAGS: &[&str] = &[
    "-P",
    "--no-pager",
    "--no-optional-locks",
    "--no-lazy-fetch",
    "--no-advice",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
];

const SUBCOMMANDS: &[&str] = &[
    "add",
    "apply",
    "blame",
    "branch",
    "cat-file",
    "check-ignore",
    "checkout",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "config",
    "count-objects",
    "describe",
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "fetch",
    "for-each-ref",
    "fsck",
    "gc",
    "grep",
    "init",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "merge",
    "merge-base",
    "mv",
    "name-rev",
    "pull",
    "push",
    "rebase",
    "reflog",
    "remote",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "rm",
    "shortlog",
    "show",
    "show-ref",
    "stash",
    "status",
    "submodule",
    "switch",
    "tag",
    "worktree",
];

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

const QUIET: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "ls-files",
    "rev-parse",
    "branch",
    "remote",
    "describe",
    "grep",
    "add",
    "tag",
    "fetch",
];

const QUIET_HOOKS: &[&str] = &["post-index-change", "reference-transaction", "pre-auto-gc"];

const NO_WORKTREE: &[&str] = &["log", "show", "blame", "rev-parse", "branch"];

const REACHES_OTHER_REPOSITORIES: &[&str] = &[
    "--submodule",
    "--recurse-submodules",
    "--show-superproject-working-tree",
];

const TRANSFER_PROGRAMS: &[&str] = &["--repo", "--exec", "--upload-pack", "--receive-pack"];

/// A `git` call with its global options resolved.
struct Call<'a> {
    dir: PathBuf,
    sub: &'a str,
    args: &'a [String],
    remote: Option<&'a str>,
}

/// One setting of a repository's own files.
#[derive(Debug, PartialEq, Eq)]
struct Setting<'a> {
    section: String,
    subsection: Option<&'a str>,
    name: String,
    value: Option<&'a str>,
}

/// A repository's folder and the files it belongs to, when they are known.
struct Repository {
    git_dir: PathBuf,
    work_tree: Option<PathBuf>,
}

/// What one check may still read.
struct Budget {
    repositories: usize,
    entries: usize,
    bytes: u64,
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

    fn read(&mut self, path: &Path) -> Proof<Option<Vec<u8>>> {
        let data = read(path, self.bytes)?;
        self.bytes -= data.as_ref().map_or(0, |d| d.len() as u64);
        Ok(data)
    }
}

/// Proves that no setting or hook of the repository `argv` uses names a program.
pub(super) fn prove(
    argv: &[String],
    cwd: Option<&str>,
    env: &[(String, String)],
) -> Result<(), Unproved> {
    if !env.iter().all(|(name, value)| variable_ok(name, value)) {
        return Err(Unproved("a GIT_ variable"));
    }
    if argv.len() == 2 && argv[1] == "--version" {
        return Ok(());
    }
    let cwd = cwd.map(Path::new).filter(|c| c.is_absolute());
    let call = call(argv, cwd.ok_or(Unproved("no working folder"))?)?;
    if has_option(call.args, REACHES_OTHER_REPOSITORIES) {
        return Err(Unproved("an option that reaches other repositories"));
    }
    let mut budget = Budget {
        repositories: REPOSITORIES_CAP,
        entries: ENTRIES_CAP,
        bytes: BYTES_CAP,
    };
    for here in resolve(&call.dir, true)?.ancestors() {
        if let Some(found) = repository_at(here)? {
            let whole = well_formed(&found.git_dir)?;
            check(&found, &call, call.remote, &mut budget)?;
            if whole {
                return Ok(());
            }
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

/// Whether `args` hold one of `options`, shortened or not.
fn has_option(args: &[String], options: &[&str]) -> bool {
    args.iter().any(|arg| {
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        name.len() > 3 && options.iter().any(|o| o.starts_with(name))
    })
}

/// Reads a plain `git` call made in `cwd`.
fn call<'a>(argv: &'a [String], cwd: &Path) -> Proof<Call<'a>> {
    let unknown = Unproved(UNKNOWN_CALL);
    let mut dir = cwd.to_owned();
    let mut words = argv.iter().skip(1);
    let mut at = 1;
    let sub = loop {
        let word = words.next().ok_or(unknown)?.as_str();
        at += 1;
        if word == "-C" {
            dir.push(words.next().ok_or(unknown)?);
            at += 1;
        } else if !FLAGS.contains(&word) {
            break word;
        }
    };
    if !SUBCOMMANDS.contains(&sub) {
        return Err(unknown);
    }
    let args = argv.get(at..).unwrap_or_default();
    Ok(Call {
        dir,
        sub,
        args,
        remote: reached(sub, args)?,
    })
}

/// Returns the remote a call reaches by name, or `None` when it reaches none.
fn reached<'a>(sub: &str, args: &'a [String]) -> Proof<Option<&'a str>> {
    let unknown = Unproved(UNKNOWN_CALL);
    let options = args.iter().any(|a| a.starts_with('-'));
    let first = args.first().map(String::as_str);
    let named = |args: &'a [String]| {
        let word = args.iter().find(|a| !a.starts_with('-'));
        Ok(Some(word.map_or("origin", String::as_str)))
    };
    match (sub, first) {
        ("fetch" | "pull" | "push", _) if !has_option(args, TRANSFER_PROGRAMS) => named(args),
        ("ls-remote", Some(address)) if !options && is_far(address) => Ok(None),
        ("ls-remote", _) if !options => named(args),
        ("clone", Some(address)) if !options && is_far(address) => Ok(None),
        ("remote", Some("show" | "update" | "prune" | "set-head")) => named(&args[1..]),
        ("remote", Some("add")) if !options => Ok(None),
        ("remote", Some("get-url" | "set-url" | "rename" | "remove" | "rm") | None) => Ok(None),
        ("remote", Some("-v" | "--verbose")) if args.len() == 1 => Ok(None),
        ("submodule", Some("status") | None) => Ok(None),
        ("fetch" | "pull" | "push" | "ls-remote" | "clone" | "remote" | "submodule", _) => {
            Err(unknown)
        }
        _ => Ok(None),
    }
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
                    return Err(Unproved("a link among a repository's files"));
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

/// Reads a one-line file that names a folder relative to its own.
fn folder_in(file: &Path, prefix: &[u8]) -> Proof<Option<PathBuf>> {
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

/// Returns the repository whose `.git` is directly in `folder`.
fn repository_at(folder: &Path) -> Proof<Option<Repository>> {
    let dot = folder.join(".git");
    let git_dir = match there(&dot)? {
        None => return Ok(None),
        Some(meta) if meta.is_dir() => dot,
        Some(_) => match folder_in(&dot, b"gitdir: ")? {
            Some(target) if well_formed(&target)? => target,
            _ => return Err(Unproved("a link to no repository")),
        },
    };
    Ok(Some(Repository {
        git_dir,
        work_tree: Some(folder.to_owned()),
    }))
}

/// Returns the folder that holds a repository's shared files.
fn common_dir(git_dir: &Path) -> Proof<PathBuf> {
    Ok(folder_in(&git_dir.join("commondir"), b"")?.unwrap_or_else(|| git_dir.to_owned()))
}

/// Whether git certainly takes `git_dir` for a repository and looks no further.
fn well_formed(git_dir: &Path) -> Proof<bool> {
    let data = read(&git_dir.join("HEAD"), POINTER_CAP)?.unwrap_or_default();
    let line = data.strip_suffix(b"\n").unwrap_or(&data);
    let named = line.starts_with(b"ref: refs/");
    let detached = matches!(line.len(), 40 | 64) && line.iter().all(u8::is_ascii_hexdigit);
    let common = common_dir(git_dir)?;
    for name in ["objects", "objects/.", "refs", "refs/."] {
        if !there(&common.join(name))?.is_some_and(|m| m.is_dir()) {
            return Ok(false);
        }
    }
    Ok(named || detached)
}

/// Whether git may take `folder` itself for a repository.
fn laid_out(folder: &Path) -> Proof<bool> {
    let has = |name: &str| Ok(there(&folder.join(name))?.is_some());
    Ok(has("HEAD")? && (has("commondir")? || (has("objects")? && has("refs")?)))
}

/// Checks one repository's settings, hooks and submodules for a call that reaches `remote`.
fn check(repo: &Repository, call: &Call, remote: Option<&str>, budget: &mut Budget) -> Proof<()> {
    budget.repository()?;
    let common = common_dir(&repo.git_dir)?;
    let linked = common != repo.git_dir;
    let mut files = vec![common.join("config"), repo.git_dir.join("config.worktree")];
    if linked {
        files.push(repo.git_dir.join("config"));
    }
    let mut hash = 20;
    let mut remotes: HashMap<String, bool> = HashMap::new();
    let mut wanted: Vec<String> = remote.iter().map(|r| (*r).to_owned()).collect();
    for (at, file) in files.iter().enumerate() {
        let Some(data) = budget.read(file)? else {
            if at == 0 {
                return Err(Unproved("no settings file"));
            }
            continue;
        };
        let text = std::str::from_utf8(&data).map_err(|_| Unproved("unreadable settings"))?;
        for setting in settings(text).ok_or(Unproved("settings that cannot be parsed"))? {
            if !setting_ok(&setting, repo, linked) {
                return Err(Unproved(RISKY_SETTING));
            }
            let value = setting.value.unwrap_or_default();
            match (
                setting.section.as_str(),
                setting.subsection,
                setting.name.as_str(),
            ) {
                ("extensions", None, "objectformat") if value != "sha1" => hash = 32,
                ("remote", Some(name), key) => {
                    let written = remotes.entry(name.to_owned()).or_default();
                    if matches!(key, "url" | "pushurl") {
                        if remote.is_some() && !is_far(value) {
                            return Err(Unproved(RISKY_REMOTE));
                        }
                        *written |= key == "url";
                    }
                }
                ("remote", None, "pushdefault") | ("branch", Some(_), "remote" | "pushremote") => {
                    wanted.push(value.to_owned());
                }
                _ => {}
            }
        }
    }
    if remote.is_some()
        && !(remotes.values().all(|written| *written)
            && wanted.iter().all(|name| remotes.contains_key(name)))
    {
        return Err(Unproved(RISKY_REMOTE));
    }
    for legacy in ["remotes", "branches"] {
        if entries(&common.join(legacy))?.is_some_and(|mut found| found.next().is_some()) {
            return Err(Unproved("a remote kept outside the settings"));
        }
    }
    check_hooks(&common.join("hooks"), call.sub, budget)?;
    if call.sub == "rebase" && there(&repo.git_dir.join("rebase-merge"))?.is_some() {
        return Err(Unproved("a rebase under way"));
    }
    if remote.is_some() {
        check_modules(&common.join("modules"), call, budget)?;
    }
    let Some(work_tree) = &repo.work_tree else {
        return Ok(());
    };
    if NO_WORKTREE.contains(&call.sub) {
        return Ok(());
    }
    let Some(index) = budget.read(&repo.git_dir.join("index"))? else {
        return Ok(());
    };
    for path in submodules(&index, hash).ok_or(Unproved("an index that cannot be read"))? {
        let inner = match resolve(&work_tree.join(OsStr::from_bytes(path)), false) {
            Ok(folder) => repository_at(&folder)?,
            Err(Unproved(MISSING)) => None,
            Err(e) => return Err(e),
        };
        match inner {
            Some(inner) => check(&inner, call, remote.map(|_| "origin"), budget)?,
            None => budget.repository()?,
        }
    }
    Ok(())
}

/// Checks the repositories kept under `folder` for submodules, in use or not.
fn check_modules(folder: &Path, call: &Call, budget: &mut Budget) -> Proof<()> {
    for entry in entries(folder)?.into_iter().flatten() {
        budget.entry()?;
        let path = entry.map_err(|_| Unproved("an unreadable folder"))?.path();
        if there(&path.join("HEAD"))?.is_some() {
            let kept = Repository {
                git_dir: resolve(&path, false)?,
                work_tree: None,
            };
            check(&kept, call, Some("origin"), budget)?;
        } else {
            check_modules(&path, call, budget)?;
        }
    }
    Ok(())
}

/// Lists `folder`, or returns `None` when it is missing; anything but a real folder is refused.
fn entries(folder: &Path) -> Proof<Option<std::fs::ReadDir>> {
    match there(folder)? {
        None => Ok(None),
        Some(meta) if meta.is_dir() => std::fs::read_dir(folder)
            .map(Some)
            .map_err(|_| Unproved("an unreadable folder")),
        Some(_) => Err(Unproved("something other than a folder")),
    }
}

/// Checks that `sub` can fire no hook in `folder`.
fn check_hooks(folder: &Path, sub: &str, budget: &mut Budget) -> Proof<()> {
    let quiet = QUIET.contains(&sub);
    for entry in entries(folder)?.into_iter().flatten() {
        budget.entry()?;
        let entry = entry.map_err(|_| Unproved("an unreadable folder"))?;
        let name = entry.file_name();
        let fires = if quiet {
            QUIET_HOOKS.iter().any(|hook| name == *hook)
        } else {
            !name.as_bytes().ends_with(b".sample")
        };
        let runs =
            |m: Metadata| m.is_symlink() || (m.is_file() && m.permissions().mode() & 0o111 != 0);
        if fires && there(&entry.path())?.is_some_and(runs) {
            return Err(Unproved(RISKY_HOOK));
        }
    }
    Ok(())
}

/// Parses the plain form of git's settings syntax; anything else is `None`.
fn settings(text: &str) -> Option<Vec<Setting<'_>>> {
    let blank = |c: char| matches!(c, ' ' | '\t');
    let word = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let mut out = Vec::new();
    let mut section: Option<(String, Option<&str>)> = None;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.chars().any(|c| c.is_ascii_control() && c != '\t') {
            return None;
        }
        let line = line.trim_matches(blank);
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.ends_with('\\') {
            return None;
        }
        if let Some(header) = line.strip_prefix('[') {
            let header = header.strip_suffix(']')?;
            let (name, sub) = match header.split_once(blank) {
                None => (header, None),
                Some((name, rest)) => {
                    let sub = rest
                        .trim_start_matches(blank)
                        .strip_prefix('"')?
                        .strip_suffix('"')?;
                    if sub.contains(['"', '\\']) {
                        return None;
                    }
                    (name, Some(sub))
                }
            };
            if !word(name) {
                return None;
            }
            section = Some((name.to_ascii_lowercase(), sub));
            continue;
        }
        let (name, value) = match line.split_once('=') {
            Some((name, value)) => (
                name.trim_end_matches(blank),
                Some(value.trim_start_matches(blank)),
            ),
            None => (line, None),
        };
        if !word(name) {
            return None;
        }
        let (section, subsection) = section.clone()?;
        out.push(Setting {
            section,
            subsection,
            name: name.to_ascii_lowercase(),
            value,
        });
    }
    Some(out)
}

/// Whether a setting is one that can start no program.
fn setting_ok(setting: &Setting, repo: &Repository, linked: bool) -> bool {
    let Setting {
        section,
        subsection,
        name,
        value,
    } = setting;
    let key = match subsection {
        Some(_) => format!("{section}.*.{name}"),
        None => format!("{section}.{name}"),
    };
    if SETTINGS.contains(&key.as_str()) {
        return true;
    }
    let Some(value) = value.filter(|v| !v.contains(['"', '\\', '#', ';'])) else {
        return false;
    };
    let no = FALSE.contains(&value.to_ascii_lowercase().as_str());
    match key.as_str() {
        "core.fsmonitor" => no,
        "core.bare" => no || linked,
        "core.worktree" => repo
            .work_tree
            .as_ref()
            .is_none_or(|own| resolve(&repo.git_dir.join(value), false).as_ref() == Ok(own)),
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

fn be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// Lists the submodule paths an index holds, or `None` when it cannot be read whole.
fn submodules(data: &[u8], hash: usize) -> Option<Vec<&[u8]>> {
    if !data.starts_with(b"DIRC") || !(2..=3).contains(&be32(data, 4)?) {
        return None;
    }
    let end = data.len().checked_sub(hash)?;
    let mut out = Vec::new();
    let mut at = 12;
    for _ in 0..be32(data, 8)? {
        let start = at;
        let mode = be32(data, start + 24)?;
        let flags = data.get(start + 40 + hash..start + 42 + hash)?;
        let flags = u16::from_be_bytes(flags.try_into().ok()?);
        at = start + 42 + hash + if flags & 0x4000 != 0 { 2 } else { 0 };
        let rest = data.get(at..end)?;
        let known = usize::from(flags & 0xfff);
        let length = if known < 0xfff {
            (rest.get(known) == Some(&0)).then_some(known)?
        } else {
            rest.iter().position(|b| *b == 0)?
        };
        let name = &rest[..length];
        at = start + ((at + length - start + 8) & !7);
        if mode & 0o170_000 == 0o160_000 {
            if name.starts_with(b"/") || name.split(|b| *b == b'/').any(|p| p == b"..") {
                return None;
            }
            out.push(name);
        }
    }
    while at < end {
        let kind = data.get(at..at + 4)?;
        if kind[0].is_ascii_lowercase() && kind != b"sdir" {
            return None;
        }
        at = at
            .checked_add(8)?
            .checked_add(usize::try_from(be32(data, at + 4)?).ok()?)?;
    }
    (at == end).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str) -> Option<Vec<String>> {
        settings(text).map(|all| {
            all.iter()
                .map(|s| format!("{}.{}", s.section, s.name))
                .collect()
        })
    }

    /// Every spelling the parser does not read exactly as git does is refused.
    #[test]
    fn settings_outside_the_plain_syntax_are_refused() {
        assert_eq!(
            keys("# note\r\n[Core]\r\n\tBare = false\r\n[remote \"a]b\"]\n url=x\n").unwrap(),
            ["core.bare", "remote.url"]
        );
        for text in [
            "[core] fsmonitor = x",
            "[core] # note",
            "[core]\n\tname = a \\\n\tfsmonitor = x",
            "[core.sub]\n\ta = b",
            "[a \"b\\\"c\"]\n\ta = b",
            "[a \"b\" \"c\"]\n\ta = b",
            "\u{feff}[core]\n\tbare = false",
            "[core]\n\tba\u{b}re = x",
            "[core]\r\tfsmonitor = x",
            "\u{a0}[core]",
            "fsmonitor = x",
            "[core]\n\tfs monitor = x",
        ] {
            assert_eq!(keys(text), None, "{text:?}");
        }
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

    /// The names read from an index never take more room than the index.
    #[test]
    fn a_hostile_index_never_grows_in_memory() {
        let entry = |strip: u8, name: &[u8]| {
            let mut entry = vec![0; 24];
            entry.extend(0o160_000_u32.to_be_bytes());
            entry.extend([0; 32]);
            entry.extend([0x0f, 0xff, strip]);
            entry.extend(name);
            entry.push(0);
            entry
        };
        let mut index = b"DIRC\0\0\0\x04".to_vec();
        index.extend(256_u32.to_be_bytes());
        index.extend(entry(0, &vec![b'a'; 1 << 20]));
        for _ in 1..256 {
            index.extend(entry(0, b""));
        }
        index.extend([0; 20]);
        let held = submodules(&index, 20).map_or(0, |n| n.iter().map(|p| p.len()).sum());
        assert!(held <= index.len(), "{held} bytes from {}", index.len());
    }

    /// One check reads no more than its budget, however many files share it.
    #[test]
    fn one_budget_covers_every_file_of_a_check() {
        let dir = tempfile::tempdir().expect("tmp");
        let file = dir.path().join("index");
        std::fs::write(&file, [0; 600]).expect("file");
        let mut budget = Budget {
            repositories: 1,
            entries: 1,
            bytes: 1_000,
        };
        assert!(budget.read(&file).is_ok_and(|d| d.is_some()));
        assert!(budget.read(&file).is_err());
        assert!(budget.repository().is_ok() && budget.repository().is_err());
        assert!(budget.entry().is_ok() && budget.entry().is_err());
    }

    /// A damaged or split index is refused, never read in part.
    #[test]
    fn an_index_that_cannot_be_read_whole_is_refused() {
        let mut index = b"DIRC\0\0\0\x02\0\0\0\0".to_vec();
        index.extend([0; 20]);
        assert_eq!(submodules(&index, 20), Some(Vec::new()));
        assert_eq!(submodules(&index[..20], 20), None);
        let mut split = b"DIRC\0\0\0\x02\0\0\0\0link\0\0\0\0".to_vec();
        split.extend([0; 20]);
        assert_eq!(submodules(&split, 20), None);
        index[11] = 1;
        assert_eq!(submodules(&index, 20), None);
        assert_eq!(submodules(b"", 20), None);
    }
}
