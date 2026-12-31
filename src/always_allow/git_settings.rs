use std::ffi::OsStr;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const SETTINGS_CAP: u64 = 256 << 10;
const INDEX_CAP: u64 = 32 << 20;
const POINTER_CAP: u64 = 4 << 10;
const REPOSITORIES_CAP: usize = 64;
const HOOKS_CAP: usize = 1_000;

pub(super) const RISKY_SETTING: &str = "a setting not known to be harmless";
pub(super) const RISKY_HOOK: &str = "a hook the command may run";

/// Why a repository is not proved harmless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unproved(pub &'static str);

type Proof<T> = Result<T, Unproved>;

const FLAGS: &[&str] = &[
    "-p",
    "--paginate",
    "-P",
    "--no-pager",
    "--no-replace-objects",
    "--no-lazy-fetch",
    "--no-optional-locks",
    "--no-advice",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
    "--exec-path",
    "--html-path",
    "--man-path",
    "--info-path",
    "--version",
    "-v",
    "--help",
    "-h",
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
    "",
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

const NO_WORKTREE: &[&str] = &["", "log", "show", "blame", "rev-parse", "branch", "remote"];

const REACHES_OTHER_REPOSITORIES: &[&str] = &[
    "--submodule",
    "--recurse-submodules",
    "--show-superproject-working-tree",
];

/// A `git` call with its global options resolved.
struct Call<'a> {
    dir: PathBuf,
    git_dir: Option<PathBuf>,
    work_tree: Option<PathBuf>,
    sub: &'a str,
    args: &'a [String],
}

/// One setting of a repository's own files.
#[derive(Debug, PartialEq, Eq)]
struct Setting<'a> {
    section: String,
    subsection: Option<&'a str>,
    name: String,
    value: Option<&'a str>,
}

/// A repository's folder and the files it belongs to.
struct Repository {
    git_dir: PathBuf,
    work_tree: PathBuf,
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
    let cwd = cwd.map(Path::new).filter(|c| c.is_absolute());
    let call = call(argv, cwd.ok_or(Unproved("no working folder"))?)?;
    let far = |arg: &String| {
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        name.len() > 3
            && REACHES_OTHER_REPOSITORIES
                .iter()
                .any(|o| o.starts_with(name))
    };
    if call.args.iter().any(far) {
        return Err(Unproved("an option that reaches other repositories"));
    }
    let mut left = REPOSITORIES_CAP;
    if let Some(git_dir) = &call.git_dir {
        let git_dir = if is_dir(git_dir)? {
            git_dir.clone()
        } else {
            pointed(git_dir)?
        };
        let work_tree = call.work_tree.clone().unwrap_or_else(|| call.dir.clone());
        return check(&Repository { git_dir, work_tree }, &call, &mut left);
    }
    let start = existing(&call.dir)?;
    for here in start.ancestors() {
        if let Some(found) = repository_at(here)? {
            let whole = well_formed(&found.git_dir)?;
            let found = Repository {
                work_tree: call.work_tree.clone().unwrap_or(found.work_tree),
                ..found
            };
            check(&found, &call, &mut left)?;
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

/// Resolves the global options of a `git` call made in `cwd`.
fn call<'a>(argv: &'a [String], cwd: &Path) -> Proof<Call<'a>> {
    let unread = Unproved("an unknown git option");
    let mut dir = cwd.to_owned();
    let (mut git_dir, mut work_tree) = (None, None);
    let mut at = 1;
    while let Some(word) = argv.get(at).filter(|w| w.starts_with('-')) {
        let next = argv.get(at + 1).map(String::as_str);
        at += 1;
        if let Some(path) = word.strip_prefix("--git-dir=") {
            git_dir = Some(path);
        } else if let Some(path) = word.strip_prefix("--work-tree=") {
            work_tree = Some(path);
        } else if matches!(word.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree") {
            let value = next.ok_or(unread)?;
            at += 1;
            match word.as_str() {
                "-C" => dir.push(value),
                "--git-dir" => git_dir = Some(value),
                "--work-tree" => work_tree = Some(value),
                _ if value.to_ascii_lowercase().starts_with("include") => return Err(unread),
                _ => {}
            }
        } else if !FLAGS.contains(&word.as_str()) && !word.starts_with("--exec-path=") {
            return Err(unread);
        }
    }
    Ok(Call {
        git_dir: git_dir.map(|p| dir.join(p)),
        work_tree: work_tree.map(|p| dir.join(p)),
        dir,
        sub: argv.get(at).map_or("", String::as_str),
        args: argv.get(at + 1..).unwrap_or_default(),
    })
}

/// Returns the deepest folder on the way to `path` that exists, with links resolved.
fn existing(path: &Path) -> Proof<PathBuf> {
    for part in path.ancestors() {
        match std::fs::canonicalize(part) {
            Ok(real) => return Ok(real),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => break,
        }
    }
    Err(Unproved("an unreadable folder"))
}

/// Returns what `path` leads to, or `None` when nothing is there.
fn stat(path: &Path) -> Proof<Option<std::fs::Metadata>> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(_) => Err(Unproved("an unreadable path")),
    }
}

fn is_dir(path: &Path) -> Proof<bool> {
    Ok(stat(path)?.is_some_and(|m| m.is_dir()))
}

/// Reads a regular file of at most `cap` bytes, or `None` when nothing is there.
pub(super) fn read(path: &Path, cap: u64) -> Proof<Option<Vec<u8>>> {
    let unreadable = Unproved("an unreadable file");
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY)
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

/// Reads a one-line file that names a path relative to `base`.
fn path_in(file: &Path, prefix: &[u8], base: &Path) -> Proof<Option<PathBuf>> {
    let Some(data) = read(file, POINTER_CAP)? else {
        return Ok(None);
    };
    let line = data
        .strip_prefix(prefix)
        .map(|l| l.strip_suffix(b"\n").unwrap_or(l))
        .filter(|l| !l.is_empty() && !l.contains(&b'\n') && !l.contains(&b'\r'))
        .ok_or(Unproved("an unreadable link to a repository"))?;
    Ok(Some(base.join(OsStr::from_bytes(line))))
}

/// Returns the whole repository a `.git` file points to.
fn pointed(file: &Path) -> Proof<PathBuf> {
    let base = file.parent().unwrap_or(Path::new("/"));
    let target = path_in(file, b"gitdir: ", base)?;
    match target {
        Some(target) if well_formed(&target)? => Ok(target),
        _ => Err(Unproved("a link to no repository")),
    }
}

/// Returns the repository whose `.git` is directly in `folder`.
fn repository_at(folder: &Path) -> Proof<Option<Repository>> {
    let dot = folder.join(".git");
    let git_dir = match stat(&dot)? {
        None => return Ok(None),
        Some(meta) if meta.is_dir() => dot,
        Some(_) => pointed(&dot)?,
    };
    Ok(Some(Repository {
        git_dir,
        work_tree: folder.to_owned(),
    }))
}

/// Returns the folder that holds a repository's shared files.
fn common_dir(git_dir: &Path) -> Proof<PathBuf> {
    Ok(path_in(&git_dir.join("commondir"), b"", git_dir)?.unwrap_or_else(|| git_dir.to_owned()))
}

/// Whether git certainly takes `git_dir` for a repository and looks no further.
fn well_formed(git_dir: &Path) -> Proof<bool> {
    let head = git_dir.join("HEAD");
    if !std::fs::symlink_metadata(&head).is_ok_and(|m| m.is_file()) {
        return Ok(false);
    }
    let data = read(&head, POINTER_CAP)?.unwrap_or_default();
    let line = data.strip_suffix(b"\n").unwrap_or(&data);
    let named = line.starts_with(b"ref: refs/");
    let detached = matches!(line.len(), 40 | 64) && line.iter().all(u8::is_ascii_hexdigit);
    let common = common_dir(git_dir)?;
    Ok(
        (named || detached)
            && is_dir(&common.join("objects/."))?
            && is_dir(&common.join("refs/."))?,
    )
}

/// Whether git may take `folder` itself for a repository.
fn laid_out(folder: &Path) -> Proof<bool> {
    if std::fs::symlink_metadata(folder.join("HEAD")).is_err() {
        return Ok(false);
    }
    Ok(stat(&folder.join("commondir"))?.is_some()
        || (stat(&folder.join("objects"))?.is_some() && stat(&folder.join("refs"))?.is_some()))
}

/// Checks one repository's settings, hooks and populated submodules.
fn check(repo: &Repository, call: &Call, left: &mut usize) -> Proof<()> {
    *left = left
        .checked_sub(1)
        .ok_or(Unproved("too many repositories"))?;
    let common = common_dir(&repo.git_dir)?;
    let linked = common != repo.git_dir;
    let mut files = vec![common.join("config"), repo.git_dir.join("config.worktree")];
    if linked {
        files.push(repo.git_dir.join("config"));
    }
    let mut hash = 20;
    for file in files {
        let Some(data) = read(&file, SETTINGS_CAP)? else {
            continue;
        };
        let text = std::str::from_utf8(&data).map_err(|_| Unproved("unreadable settings"))?;
        for setting in settings(text).ok_or(Unproved("settings that cannot be parsed"))? {
            if !setting_ok(&setting, repo, linked, call.sub == "push") {
                return Err(Unproved(RISKY_SETTING));
            }
            if setting.section == "extensions"
                && setting.name == "objectformat"
                && setting.value != Some("sha1")
            {
                hash = 32;
            }
        }
    }
    for legacy in ["remotes", "branches"] {
        if holds_entries(&common.join(legacy))? {
            return Err(Unproved("a remote kept outside the settings"));
        }
    }
    check_hooks(&common.join("hooks"), call.sub)?;
    if call.sub == "rebase" && stat(&repo.git_dir.join("rebase-merge"))?.is_some() {
        return Err(Unproved("a rebase under way"));
    }
    let fetches = matches!(call.sub, "fetch" | "pull" | "submodule")
        || (call.sub == "remote" && call.args.iter().any(|a| a == "update"));
    if fetches && holds_entries(&common.join("modules"))? {
        return Err(Unproved("submodules a fetch may enter"));
    }
    if NO_WORKTREE.contains(&call.sub) {
        return Ok(());
    }
    let Some(index) = read(&repo.git_dir.join("index"), INDEX_CAP)? else {
        return Ok(());
    };
    for path in submodules(&index, hash).ok_or(Unproved("an index that cannot be read"))? {
        let folder = repo.work_tree.join(OsStr::from_bytes(&path));
        if let Some(inner) = repository_at(&folder)? {
            check(&inner, call, left)?;
        }
    }
    Ok(())
}

fn holds_entries(folder: &Path) -> Proof<bool> {
    match std::fs::read_dir(folder) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Unproved("an unreadable folder")),
    }
}

/// Checks that `sub` can fire no hook in `folder`.
fn check_hooks(folder: &Path, sub: &str) -> Proof<()> {
    let runs = |path: &Path| {
        Ok(stat(path)?.is_some_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
    };
    let fired = Unproved(RISKY_HOOK);
    if QUIET.contains(&sub) {
        for name in QUIET_HOOKS {
            if runs(&folder.join(name))? {
                return Err(fired);
            }
        }
        return Ok(());
    }
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Unproved("an unreadable folder")),
    };
    for (seen, entry) in entries.enumerate() {
        let entry = entry.map_err(|_| Unproved("an unreadable folder"))?;
        if seen >= HOOKS_CAP
            || (!entry.file_name().as_bytes().ends_with(b".sample") && runs(&entry.path())?)
        {
            return Err(fired);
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
fn setting_ok(setting: &Setting, repo: &Repository, linked: bool, push: bool) -> bool {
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
        "core.worktree" => {
            let named = std::fs::canonicalize(repo.git_dir.join(value));
            let real = std::fs::canonicalize(&repo.work_tree);
            matches!((named, real), (Ok(a), Ok(b)) if a == b)
        }
        "remote.*.url" | "remote.*.pushurl" => address_ok(value) && !(push && is_local(value)),
        "submodule.*.url" => address_ok(value),
        "submodule.*.update" => matches!(value, "checkout" | "rebase" | "merge" | "none"),
        "remote.pushdefault" | "branch.*.remote" | "branch.*.pushremote" => {
            value == "." || (address_ok(value) && !(push && value.contains(['/', ':'])))
        }
        _ => false,
    }
}

/// Whether a remote's address uses only git's own transports.
fn address_ok(address: &str) -> bool {
    if address.is_empty() || address.starts_with('-') || address.contains("::") {
        return false;
    }
    address.split_once("://").is_none_or(|(scheme, rest)| {
        matches!(scheme, "https" | "http" | "ssh" | "git" | "file") && !rest.starts_with('-')
    })
}

/// Whether an address names a folder on this machine.
fn is_local(address: &str) -> bool {
    if address.contains("://") {
        return address.starts_with("file:");
    }
    address
        .split_once(':')
        .is_none_or(|(host, _)| host.contains('/'))
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// Lists the submodule paths an index holds, or `None` when it cannot be read whole.
fn submodules(data: &[u8], hash: usize) -> Option<Vec<Vec<u8>>> {
    let version = be32(data, 4)?;
    if !data.starts_with(b"DIRC") || !(2..=4).contains(&version) {
        return None;
    }
    let end = data.len().checked_sub(hash)?;
    let mut out = Vec::new();
    let mut name: Vec<u8> = Vec::new();
    let mut at = 12;
    for _ in 0..be32(data, 8)? {
        let start = at;
        let mode = be32(data, start + 24)?;
        let flags = data.get(start + 40 + hash..start + 42 + hash)?;
        let flags = u16::from_be_bytes(flags.try_into().ok()?);
        at = start + 42 + hash + if flags & 0x4000 != 0 { 2 } else { 0 };
        if version == 4 {
            let mut byte = *data.get(at)?;
            at += 1;
            let mut strip = usize::from(byte & 127);
            while byte & 128 != 0 {
                byte = *data.get(at)?;
                at += 1;
                strip = strip.checked_add(1)?.checked_mul(128)? + usize::from(byte & 127);
            }
            name.truncate(name.len().checked_sub(strip)?);
        } else {
            name.clear();
        }
        let rest = data.get(at..end)?;
        let known = usize::from(flags & 0xfff);
        let length = if version < 4 && known < 0xfff {
            (rest.get(known) == Some(&0)).then_some(known)?
        } else {
            rest.iter().position(|b| *b == 0)?
        };
        name.extend_from_slice(&rest[..length]);
        at += length;
        at = if version == 4 {
            at + 1
        } else {
            start + ((at - start + 8) & !7)
        };
        if mode & 0o170_000 == 0o160_000 {
            if name.starts_with(b"/") || name.split(|b| *b == b'/').any(|p| p == b"..") {
                return None;
            }
            out.push(name.clone());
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

    /// Only git's own transports are addresses, and a push never goes to a local folder.
    #[test]
    fn an_address_that_can_start_a_program_is_refused() {
        for ok in [
            "https://example.com/a.git",
            "ssh://git@example.com:22/a",
            "git@example.com:a/b.git",
            "/srv/a.git",
            "../a",
            "file:///srv/a",
        ] {
            assert!(address_ok(ok), "{ok}");
        }
        for bad in [
            "ext::sh -c x",
            "foo::https://example.com",
            "foo://example.com",
            "-oProxyCommand=x",
            "ssh://-oProxyCommand=x/a",
            "",
        ] {
            assert!(!address_ok(bad), "{bad}");
        }
        for local in ["/srv/a.git", "../a", "a", "./a:b", "file:///srv/a"] {
            assert!(is_local(local), "{local}");
        }
        for far in ["https://example.com/a", "git@example.com:a/b"] {
            assert!(!is_local(far), "{far}");
        }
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
