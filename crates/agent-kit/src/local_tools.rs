//! The Local agent's tools (`agent_core::local_agent::Tool`), run by its runner in the thread's
//! folder. Blocking; each is bounded (file sizes, result counts, a command's time).
//!
//! What may run without asking is decided before a tool runs (`agent_core::local_agent::gate`),
//! and [`must_ask`] tells it whether a call reaches past that: its path is resolved once through
//! any symbolic link ([`target`]), so a link pointing out of the folder counts as outside, and a
//! link that cannot be resolved (a dangling one) does too; a write of a sensitive or hard-linked
//! file asks as a write outside does.
//!
//! A call is then bound to what was judged, however long its approval took ([`run_judged`]): a
//! path that leads elsewhere by then is refused, and its folders are opened one at a time from
//! the thread's folder (or `/` for an approved call outside it) without following any link
//! (`O_NOFOLLOW`), and the file is opened in the last of them the same way. A folder swapped for
//! a link meanwhile fails the call instead of redirecting it, and a write judged inside never
//! lands outside. A write replaces the file whole (a new file beside it, then `renameat`). Files
//! are opened without blocking and read only when they are regular files, at most a fixed size:
//! a pipe or a device is refused.

use std::ffi::{CString, OsStr};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_core::local_agent::Tool;
use serde_json::Value;

/// The largest file read whole.
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
/// The most of a command's output kept (each of stdout and stderr); the rest is drained unseen.
const MAX_COMMAND_OUTPUT: usize = 256 * 1024;
/// Lines shown by a read with no limit.
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LIST: usize = 1000;
const MAX_MATCHES: usize = 200;
const MAX_SEARCH_FILE: u64 = 2 * 1024 * 1024;
const MAX_MATCH_LINE: usize = 300;
const DEFAULT_COMMAND_SECS: u64 = 120;
const MAX_COMMAND_SECS: u64 = 600;
/// Folders a search never walks into: generated or vendored trees.
const SKIPPED_DIRS: [&str; 6] = [
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    ".cache",
];

/// `path` made absolute against `cwd`, with `.` and `..` resolved by name.
pub fn absolute(cwd: &Path, path: &str) -> PathBuf {
    let joined = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `path` with its deepest existing ancestor resolved through symbolic links, so a link that
/// leaves a folder is seen to leave it. `None` when it cannot be told where the path leads: a
/// component that is a link to nothing (it would be followed to wherever it names), or an
/// ancestor that cannot be resolved.
fn resolved(path: &Path) -> Option<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        // A dangling link: `exists` follows it and says no, but writing through it would not.
        if std::fs::symlink_metadata(&existing).is_ok() {
            return None;
        }
        let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
            return None;
        };
        rest.push(name.to_owned());
        existing = parent.to_path_buf();
    }
    let mut out = existing.canonicalize().ok()?;
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    Some(out)
}

/// The thread's folder, pinned when the agent starts: the path it was given, where that led
/// then, and the folder itself, open. Writes and commands are anchored to the open folder, so
/// the folder renamed or replaced by a link later never moves them, and a path that no longer
/// leads into it is outside.
#[derive(Debug)]
pub struct Workspace {
    /// As given: relative tool paths are joined to it.
    cwd: PathBuf,
    /// Where it led when opened.
    root: PathBuf,
    folder: OwnedFd,
    /// The user's homes, resolved, for the dotfile rule of [`read_must_ask`]: `$HOME` and the
    /// account's own, which an environment may not agree on. Empty when neither resolves, and
    /// then every dot-named path asks and so does every search.
    homes: Vec<PathBuf>,
}

/// The account's home from the password database, whatever `$HOME` says.
fn account_home() -> Option<PathBuf> {
    // SAFETY: getpwuid_r writes only into `pwd` and `buf`, both owned here and sized as given;
    // `pw_dir` points into `buf`, read before `buf` is dropped.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as libc::c_char; 16 * 1024];
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let r = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        );
        if r != 0 || found.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr(pwd.pw_dir).to_bytes();
        (!dir.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(dir)))
    }
}

impl Workspace {
    /// [`Self::open_with_homes`] with `$HOME` and the account's home.
    pub fn open(cwd: &Path) -> Result<Self, String> {
        let env = std::env::var_os("HOME").map(PathBuf::from);
        Self::open_with_homes(cwd, env.iter().cloned().chain(account_home()))
    }

    /// [`Self::open_with_homes`] with only `home` (none: home unknown).
    pub fn open_with_home(cwd: &Path, home: Option<&Path>) -> Result<Self, String> {
        Self::open_with_homes(cwd, home.map(Path::to_path_buf))
    }

    pub fn open_with_homes(
        cwd: &Path,
        homes: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self, String> {
        let root = cwd
            .canonicalize()
            .map_err(|e| format!("Cannot open the thread's folder {}: {e}", cwd.display()))?;
        let folder = open_at(
            None,
            &cstring(root.as_os_str())?,
            libc::O_DIRECTORY | libc::O_RDONLY | libc::O_NOFOLLOW,
            0,
        )
        .map_err(|e| format!("Cannot open the thread's folder {}: {e}", cwd.display()))?;
        let mut resolved_homes: Vec<PathBuf> = Vec::new();
        for home in homes {
            if let Ok(real) = home.canonicalize() {
                if !resolved_homes.contains(&real) {
                    resolved_homes.push(real);
                }
            }
        }
        Ok(Self {
            cwd: cwd.to_path_buf(),
            root,
            folder,
            homes: resolved_homes,
        })
    }

    /// The homes `dir` (resolved) is, or is above.
    fn homes_under<'a>(&'a self, dir: &'a Path) -> impl Iterator<Item = &'a Path> {
        self.homes
            .iter()
            .map(PathBuf::as_path)
            .filter(move |h| h.starts_with(dir))
    }

    /// Whether `target` is a top-level dotfile or dot-folder (or below one) of a home that
    /// `dir` holds, or, with no home known, has a dot-named component below `dir`.
    fn home_dotfile(&self, dir: &Path, target: &Path) -> bool {
        let first_is_dot = |rel: &Path| {
            lowered(rel)
                .into_iter()
                .next()
                .is_some_and(|first| first.starts_with('.'))
        };
        if self.homes.is_empty() {
            return target
                .strip_prefix(dir)
                .is_ok_and(|rel| lowered(rel).iter().any(|n| n.starts_with('.')));
        }
        self.homes_under(dir)
            .any(|home| target.strip_prefix(home).is_ok_and(first_is_dot))
    }

    /// Whether `target` (resolved, inside the folder) is sensitive: a name
    /// `agent_core::sensitive` lists below the folder, or, when the folder holds a home, a
    /// top-level dotfile or dot-folder of that home.
    fn sensitive(&self, target: &Path) -> bool {
        target
            .strip_prefix(&self.root)
            .is_ok_and(|rel| agent_core::sensitive::names_sensitive(&lowered(rel)))
            || self.home_dotfile(&self.root, target)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
}

/// Whether `path` (relative to the thread's folder or absolute) is inside the folder as it was
/// pinned, links followed. Anything that cannot be resolved is outside: it asks.
pub fn inside(ws: &Workspace, path: &str) -> bool {
    resolved(&absolute(&ws.cwd, path)).is_some_and(|p| p.starts_with(&ws.root))
}

/// The path a read-only `tool` call names: `file_path` for a read, `path` for a listing, and
/// for a search its `path` or the folder itself.
fn read_path(tool: Tool, input: &Value) -> Option<&str> {
    let key = if tool == Tool::ReadFile {
        "file_path"
    } else {
        "path"
    };
    input
        .get(key)
        .and_then(Value::as_str)
        .or((tool == Tool::Search).then_some("."))
}

/// `rel`'s component names, lowercased, as the sensitive list compares them.
fn lowered(rel: &Path) -> Vec<String> {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// Whether a file has a second hard link, which may name it from outside the folder.
fn hard_linked(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file() && meta.nlink() > 1
}

/// Whether a read-only `tool` call must ask, on the lines of the agy hook's read policy: its
/// path leads outside the folder (links followed, so one that stays inside is judged where it
/// leads; one that cannot be resolved counts as outside), names a sensitive file
/// ([`Workspace::sensitive`]) or a file with a second hard link, or, for a search, is a home or
/// above one (any search, when no home is known). Anything it cannot tell asks.
pub fn read_must_ask(ws: &Workspace, tool: Tool, input: &Value) -> bool {
    must_ask(ws, tool, target(ws, tool, input).as_deref())
}

/// The path a file `tool` call names, as written: `file_path` for a write or an edit,
/// [`read_path`] for a read. `None` for a command.
pub(crate) fn named_path(tool: Tool, input: &Value) -> Option<&str> {
    match tool {
        Tool::RunCommand => None,
        Tool::WriteFile | Tool::EditFile => input.get("file_path").and_then(Value::as_str),
        Tool::ReadFile | Tool::ListDir | Tool::Search => read_path(tool, input),
    }
}

/// Where the path a file `tool` call names leads now, links followed: what the call is judged
/// on ([`must_ask`]), shown with on its card, and then bound to when it runs ([`run_judged`]).
/// `None` for a command, or for a path it cannot be told where it leads (a link to nothing).
pub fn target(ws: &Workspace, tool: Tool, input: &Value) -> Option<PathBuf> {
    named_path(tool, input).and_then(|p| resolved(&absolute(&ws.cwd, p)))
}

/// What a card for a file `tool` call adds to the path it names: where it leads (`target`), when
/// that is not the path itself, so the card shows what was judged and is what runs; and, for a
/// write of a file with a second hard link, that only this name gets the new content.
pub fn card_note(
    ws: &Workspace,
    tool: Tool,
    input: &Value,
    target: Option<&Path>,
) -> Option<String> {
    let named = absolute(&ws.cwd, named_path(tool, input)?);
    // The folder's own path, given through a link, is not worth a note.
    let named = match named.strip_prefix(&ws.cwd) {
        Ok(rel) => ws.root.join(rel),
        Err(_) => named,
    };
    let Some(target) = target else {
        return Some("Leads through a link that names nothing".to_owned());
    };
    let mut notes = Vec::new();
    if target != named {
        notes.push(format!("Leads to {}", target.display()));
    }
    if tool.writes() && std::fs::symlink_metadata(target).is_ok_and(|m| hard_linked(&m)) {
        notes.push(
            "This file has another hard link: the write replaces this name only, and the other \
             link keeps the old content"
                .to_owned(),
        );
    }
    (!notes.is_empty()).then(|| notes.join(". "))
}

/// Whether a file `tool` call, judged at `target` (what [`target`] gave), reaches past what may
/// run unasked. A write: outside the folder, a sensitive file ([`Workspace::sensitive`], the
/// same list the agy hook's Accept edits asks about, a home's dotfiles included when the folder
/// is that home or above it), or a file with a second hard link, which may name it from
/// elsewhere. A read: as [`read_must_ask`] says. A command never: the gate decides it. Anything
/// it cannot tell (no target) asks.
pub fn must_ask(ws: &Workspace, tool: Tool, target: Option<&Path>) -> bool {
    if tool == Tool::RunCommand {
        return false;
    }
    let Some(target) = target else {
        return true;
    };
    if !target.starts_with(&ws.root) || ws.sensitive(target) {
        return true;
    }
    if std::fs::symlink_metadata(target).is_ok_and(|m| hard_linked(&m)) {
        return true;
    }
    tool == Tool::Search && (ws.homes.is_empty() || ws.homes_under(target).next().is_some())
}

/// Opens `target` (resolved) inside the pinned folder, one component at a time from the folder
/// opened when the agent started and never through a link (`O_NOFOLLOW`): the path was judged
/// with every link resolved, so a component that became a link since fails the open instead of
/// redirecting it. `None` when `target` is not inside the folder.
fn open_inside(
    ws: &Workspace,
    target: &Path,
    leaf: libc::c_int,
) -> Option<std::io::Result<OwnedFd>> {
    let rel = target.strip_prefix(&ws.root).ok()?;
    Some(
        ws.folder
            .try_clone()
            .and_then(|base| open_below(base, rel, leaf)),
    )
}

/// Opens `rel` below the open folder `base`, one component at a time and never through a link
/// (`O_NOFOLLOW`); its folders are only passed through (`O_PATH`), and its last component is
/// opened with `leaf`. `rel` empty opens `base` itself.
pub(crate) fn open_below(base: OwnedFd, rel: &Path, leaf: libc::c_int) -> std::io::Result<OwnedFd> {
    let names: Vec<_> = rel.components().map(|c| c.as_os_str().to_owned()).collect();
    let Some((last, folders)) = names.split_last() else {
        return Ok(base);
    };
    let invalid = |_| std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let mut dir = base;
    for name in folders {
        let name = CString::new(name.as_bytes()).map_err(invalid)?;
        dir = open_at(
            Some(&dir),
            &name,
            libc::O_DIRECTORY | libc::O_PATH | libc::O_NOFOLLOW,
            0,
        )?;
    }
    let name = CString::new(last.as_bytes()).map_err(invalid)?;
    open_at(Some(&dir), &name, leaf | libc::O_NOFOLLOW, 0)
}

/// Opens what a read was judged to reach, `target` (resolved): inside the folder, bound to the
/// folder ([`open_inside`]); outside it (an approved read), from `/` the same way, so a link
/// that appeared on the way since fails it instead of leading somewhere else.
fn open_for_read(
    ws: &Workspace,
    shown: &Path,
    target: &Path,
    leaf: libc::c_int,
) -> Result<OwnedFd, String> {
    let opened = match open_inside(ws, target, leaf) {
        Some(opened) => opened,
        None => open_at(
            None,
            &cstring(OsStr::new("/"))?,
            libc::O_DIRECTORY | libc::O_PATH,
            0,
        )
        .and_then(|root| open_below(root, target.strip_prefix("/").unwrap_or(target), leaf)),
    };
    opened.map_err(|e| {
        if e.raw_os_error() == Some(libc::ELOOP) || e.raw_os_error() == Some(libc::ENOTDIR) {
            format!(
                "{} is not as it was judged (a part of its path is not a folder, or is a link \
                 now), so nothing was read",
                shown.display()
            )
        } else {
            format!("Cannot read {}: {e}", shown.display())
        }
    })
}

/// What an entry of a folder is, never following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Folder,
    File,
    Other,
}

/// The entries of an open folder (`.` and `..` left out), read from the folder itself, so
/// neither its path nor `/proc` is needed.
fn entries_of(dir: &OwnedFd) -> std::io::Result<Vec<(std::ffi::OsString, Kind)>> {
    let dup = dir.try_clone()?;
    // SAFETY: on success fdopendir owns `dup`'s descriptor, released by closedir below; on
    // failure it owns nothing and `dup` closes it.
    let stream = unsafe { libc::fdopendir(dup.as_raw_fd()) };
    if stream.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    std::mem::forget(dup);
    // A duplicate shares its position with the folder it came from (the pinned folder among
    // them, listed again and again): always read from the start.
    // SAFETY: `stream` is open.
    unsafe { libc::rewinddir(stream) };
    let mut out = Vec::new();
    let result = loop {
        // SAFETY: `stream` is open; errno is reset so an end can be told from a failure.
        let ent = unsafe {
            *libc::__errno_location() = 0;
            libc::readdir(stream)
        };
        if ent.is_null() {
            let err = std::io::Error::last_os_error();
            break if err.raw_os_error().unwrap_or(0) == 0 {
                Ok(())
            } else {
                Err(err)
            };
        }
        // SAFETY: readdir returned an entry valid until the next call; its name is
        // NUL-terminated, and the name is copied before that call.
        let (name, d_type) = unsafe {
            (
                std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()).to_owned(),
                (*ent).d_type,
            )
        };
        if matches!(name.as_bytes(), b"." | b"..") {
            continue;
        }
        let kind = match d_type {
            libc::DT_DIR => Kind::Folder,
            libc::DT_REG => Kind::File,
            libc::DT_UNKNOWN => {
                // SAFETY: an all-zero stat is valid for fstatat to fill; `name` is
                // NUL-terminated and `dir` an open folder.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                let r = unsafe {
                    libc::fstatat(
                        dir.as_raw_fd(),
                        name.as_ptr(),
                        &mut st,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                match st.st_mode & libc::S_IFMT {
                    _ if r != 0 => Kind::Other,
                    libc::S_IFDIR => Kind::Folder,
                    libc::S_IFREG => Kind::File,
                    _ => Kind::Other,
                }
            }
            _ => Kind::Other,
        };
        out.push((OsStr::from_bytes(name.as_bytes()).to_owned(), kind));
    };
    // SAFETY: `stream` is open and closed once, here.
    unsafe { libc::closedir(stream) };
    result.map(|()| out)
}

fn text<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key} is required"))
}

/// [`run_judged`], judged where the call's path leads now.
pub fn run(
    tool: Tool,
    input: &Value,
    ws: &Workspace,
    may_leave: bool,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let judged = target(ws, tool, input);
    run_judged(tool, input, ws, may_leave, judged.as_deref(), cancel)
}

/// Runs `tool` with `input` in the thread's folder: what the model is told, or why it failed.
/// `judged` is where its path led when it was judged and shown ([`target`]): resolved once more
/// now, a path that leads anywhere else is refused, and what runs is opened at `judged`, one
/// component at a time without following a link. `may_leave` says a call [`must_ask`] asks for
/// was approved (or every request is: Bypass): a write outside the folder or of a sensitive or
/// hard-linked file, or such a read. Without it such a call is refused, and a write or read is
/// opened bound to the folder ([`open_inside`]), a file with a second hard link refused. A
/// search never reads a sensitive file, approved or not. `cancel` stops a running command (its
/// whole process group) or a search, when it is set.
pub fn run_judged(
    tool: Tool,
    input: &Value,
    ws: &Workspace,
    may_leave: bool,
    judged: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    tool.validate_arguments(input).map_err(str::to_owned)?;
    let Some(named) = named_path(tool, input) else {
        return run_command(input, ws, cancel);
    };
    let shown = absolute(&ws.cwd, named);
    let done = if tool.writes() { "written" } else { "read" };
    let Some(now) = target(ws, tool, input) else {
        return Err(format!(
            "{} leads through a link that names nothing; nothing was {done}",
            shown.display()
        ));
    };
    if judged != Some(now.as_path()) {
        return Err(format!(
            "{} leads somewhere else than when it was judged (a link or a folder on its way \
             changed); nothing was {done}",
            shown.display()
        ));
    }
    if !may_leave && must_ask(ws, tool, Some(&now)) {
        return Err(format!(
            "{} now leads outside the folder, to a sensitive file or to one with another hard link; \
             nothing was {done}",
            shown.display()
        ));
    }
    match tool {
        Tool::ReadFile => read_file(input, ws, may_leave, &shown, &now),
        Tool::ListDir => list_dir(ws, &shown, &now),
        Tool::Search => search(input, ws, &shown, &now, cancel),
        Tool::WriteFile => write_file(input, ws, may_leave, &shown, &now),
        Tool::EditFile => edit_file(input, ws, may_leave, &shown, &now),
        Tool::RunCommand => run_command(input, ws, cancel),
    }
}

fn cstring(part: &OsStr) -> Result<CString, String> {
    CString::new(part.as_bytes()).map_err(|_| "The path holds a NUL byte".to_owned())
}

/// `openat(2)` relative to `dir` (the process's folder when `None`), close-on-exec.
pub(crate) fn open_at(
    dir: Option<&OwnedFd>,
    name: &CString,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> std::io::Result<OwnedFd> {
    let base = dir.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    // SAFETY: `name` is a valid NUL-terminated string and `base` an open folder (or AT_FDCWD).
    let fd = unsafe { libc::openat(base, name.as_ptr(), flags | libc::O_CLOEXEC, mode) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened here and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The open text of a regular file, at most `max` bytes: a folder, a pipe or a device is
/// refused (it was opened without blocking, so a pipe never hangs the open), and the read itself
/// is bounded, whatever the file's size said.
fn read_open(fd: OwnedFd, shown: &Path, max: u64) -> Result<String, String> {
    read_open_bytes(fd, shown, max).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// [`read_open`]'s bytes, as they are.
fn read_open_bytes(fd: OwnedFd, shown: &Path, max: u64) -> Result<Vec<u8>, String> {
    let file = std::fs::File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| format!("Cannot read {}: {e}", shown.display()))?;
    if meta.is_dir() {
        return Err(format!("{} is a folder; use list_dir", shown.display()));
    }
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", shown.display()));
    }
    if meta.len() > max {
        return Err(format!(
            "{} is {} MB, too large to read whole",
            shown.display(),
            meta.len() / (1024 * 1024)
        ));
    }
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read {}: {e}", shown.display()))?;
    if bytes.len() as u64 > max {
        return Err(format!("{} grew too large to read whole", shown.display()));
    }
    Ok(bytes)
}

/// The folder a write of `shown` lands in, and the file's name in it, for the `target` it was
/// judged to reach ([`target`]): each folder from the pinned thread folder (or from `/`, only
/// when `may_leave`) is opened in turn without following a link, made when `create` and
/// missing. A folder that became a link, or a path that leads outside when it may not (the
/// thread's folder itself replaced included), fails it.
fn write_target(
    ws: &Workspace,
    shown: &Path,
    target: &Path,
    may_leave: bool,
    create: bool,
) -> Result<(OwnedFd, CString), String> {
    let changed = |e: std::io::Error| {
        format!(
            "A folder on the way to {} changed (it is a link now, or gone), so nothing was \
             written: {e}",
            shown.display()
        )
    };
    // Inside: from the folder opened when the agent started, never from its path again.
    let (base, rel) = match target.strip_prefix(&ws.root) {
        Ok(rel) => (ws.folder.try_clone().map_err(changed)?, rel.to_path_buf()),
        Err(_) if may_leave => (
            open_at(
                None,
                &cstring(OsStr::new("/"))?,
                libc::O_DIRECTORY | libc::O_RDONLY,
                0,
            )
            .map_err(changed)?,
            target.strip_prefix("/").unwrap_or(target).to_path_buf(),
        ),
        Err(_) => {
            return Err(format!(
                "{} now leads outside the folder; nothing was written",
                shown.display()
            ))
        }
    };
    let names: Vec<_> = rel.components().map(|c| c.as_os_str().to_owned()).collect();
    let Some((last, folders)) = names.split_last() else {
        return Err(format!("{} is a folder", shown.display()));
    };
    let folder_flags = libc::O_DIRECTORY | libc::O_RDONLY | libc::O_NOFOLLOW;
    let mut dir = base;
    for name in folders {
        let name = cstring(name)?;
        let next = match open_at(Some(&dir), &name, folder_flags, 0) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
                // SAFETY: `dir` is an open folder and `name` a valid NUL-terminated string.
                if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(format!(
                            "Cannot create a folder for {}: {e}",
                            shown.display()
                        ));
                    }
                }
                open_at(Some(&dir), &name, folder_flags, 0).map_err(changed)?
            }
            Err(e) => return Err(changed(e)),
        };
        dir = next;
    }
    Ok((dir, cstring(last)?))
}

/// `fstatat(2)` of `name` in `dir`, never following a link.
fn stat_at(dir: &OwnedFd, name: &CString) -> std::io::Result<libc::stat> {
    // SAFETY: `st` is written by fstatat only; `dir` is an open folder and `name` a valid
    // NUL-terminated string.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(st)
    }
}

/// What a file being written beside its target is named: a dot file that says it is the app's,
/// the start of the target's name (at most [`TEMP_NAME_KEPT`] bytes, so the name stays short),
/// this process and a counter. A stale one left by a crash reads as what it is.
const TEMP_MARK: &str = ".agent-terminal-write";
const TEMP_NAME_KEPT: usize = 64;

fn temp_name(target: &CString) -> CString {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let bytes = target.as_bytes();
    let mut kept = bytes[..bytes.len().min(TEMP_NAME_KEPT)].to_vec();
    kept.retain(|b| *b != b'/');
    let mut name = format!("{TEMP_MARK}.").into_bytes();
    name.extend_from_slice(&kept);
    name.extend_from_slice(format!(".{}-{n}.tmp", std::process::id()).as_bytes());
    CString::new(name).unwrap_or_default()
}

/// Whether a failed replace of a file is one an in-place write can do instead: its folder may
/// not be written (`EACCES`, `EPERM`), or it is a mount point of its own (`EBUSY`, `EXDEV`).
fn replace_refused(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::EBUSY | libc::EXDEV)
    )
}

/// `fstat(2)` of an open file.
fn stat_fd(fd: &OwnedFd) -> std::io::Result<libc::stat> {
    // SAFETY: `st` is written by fstat only; `fd` is an open file descriptor.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(st)
    }
}

/// Whether `now` is still the regular file `was` describes, with one link.
fn same_single_file(now: &libc::stat, was: &libc::stat) -> bool {
    now.st_mode & libc::S_IFMT == libc::S_IFREG
        && now.st_dev == was.st_dev
        && now.st_ino == was.st_ino
        && now.st_nlink == 1
}

/// Writes `content` over the file `name` in `dir` in place: the old way, for a file that cannot
/// be replaced. Nothing is opened for writing before it is known what it is: the name is first
/// opened only as a reference (`O_PATH`, never following a link, which opens no device and no
/// pipe) and checked to be the regular file `was` describes with one link; only that file is
/// then opened for writing, through `/proc/self/fd`, and checked again. Without `/proc` it is
/// refused rather than opened blind.
fn write_in_place(
    dir: &OwnedFd,
    name: &CString,
    was: &libc::stat,
    content: &str,
) -> std::io::Result<()> {
    write_in_place_via(dir, name, was, content, "/proc/self/fd")
}

/// [`write_in_place`], with the folder of the process's open files given (`/proc/self/fd`).
fn write_in_place_via(
    dir: &OwnedFd,
    name: &CString,
    was: &libc::stat,
    content: &str,
    fd_folder: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    let changed = || std::io::Error::other("it changed since it was checked");
    let reference = open_at(Some(dir), name, libc::O_PATH | libc::O_NOFOLLOW, 0)?;
    if !same_single_file(&stat_fd(&reference)?, was) {
        return Err(changed());
    }
    let reopen =
        CString::new(format!("{fd_folder}/{}", reference.as_raw_fd())).map_err(|_| changed())?;
    let fd = open_at(None, &reopen, libc::O_WRONLY | libc::O_NONBLOCK, 0).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            std::io::Error::other(
                "it cannot be replaced, and without /proc it is not written in place",
            )
        } else {
            e
        }
    })?;
    if !same_single_file(&stat_fd(&fd)?, was) {
        return Err(changed());
    }
    let file = std::fs::File::from(fd);
    file.set_len(0)?;
    (&file).write_all(content.as_bytes())?;
    file.sync_all()
}

/// Gives the open file `file` the owner and group `uid` and `gid` (`fchown(2)`).
fn chown_file(file: &std::fs::File, uid: libc::uid_t, gid: libc::gid_t) -> std::io::Result<()> {
    // SAFETY: `file` is an open file descriptor.
    if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Writes `content` as the file `name` in the open folder `dir`, whole or not at all: it is
/// written to a new file beside it, which then replaces it (`renameat`), so no reader ever sees
/// a part and a failed write leaves the old file as it was. What is there must be a regular file
/// (a link is never followed nor replaced, a pipe is never opened) and, unless `approved`, have
/// no second hard link (with one, only this name gets the new content). The new file keeps the
/// old one's permissions, owner and group. A file with one link that cannot be replaced (its
/// folder read-only to us, or a mount of its own), or whose owner or group the new file could
/// not take, is written in place instead ([`write_in_place`]); a file with a second link whose
/// owner or group cannot be kept is replaced readable by its new owner only. The new file is
/// removed on every failure.
fn write_at(
    dir: &OwnedFd,
    name: &CString,
    shown: &Path,
    content: &str,
    approved: bool,
) -> Result<(), String> {
    write_at_with(dir, name, shown, content, approved, chown_file)
}

/// [`write_at`], with `chown` giving the new file its owner and group.
fn write_at_with(
    dir: &OwnedFd,
    name: &CString,
    shown: &Path,
    content: &str,
    approved: bool,
    chown: impl Fn(&std::fs::File, libc::uid_t, libc::gid_t) -> std::io::Result<()>,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let fail = |e: std::io::Error| format!("Cannot write {}: {e}", shown.display());
    let existing = match stat_at(dir, name) {
        Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFREG => {
            return Err(format!(
                "{} is not a regular file; nothing was written",
                shown.display()
            ))
        }
        Ok(st) if st.st_nlink > 1 && !approved => {
            return Err(format!(
                "{} has another hard link now; nothing was written",
                shown.display()
            ))
        }
        Ok(st) => Some(st),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(fail(e)),
    };
    // In place only for a file with one link: with two, the card said the other keeps its content.
    let single = existing.filter(|st| st.st_nlink == 1);
    let in_place = |st: &libc::stat| write_in_place(dir, name, st, content).map_err(fail);
    let refused = |e: std::io::Error| match &single {
        Some(st) if replace_refused(&e) => in_place(st),
        _ => Err(fail(e)),
    };
    let temp = temp_name(name);
    let fd = match open_at(
        Some(dir),
        &temp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        existing.map_or(0o666, |_| 0o600),
    ) {
        Ok(fd) => fd,
        // Nothing was made: a folder we may not write in.
        Err(e) => return refused(e),
    };
    let file = std::fs::File::from(fd);
    // Whether the new file took the old one's owner and group.
    let mut owned = true;
    let written = (|| {
        (&file).write_all(content.as_bytes())?;
        if let Some(st) = &existing {
            owned = chown(&file, st.st_uid, st.st_gid).is_ok();
            // Never more readable than meant: without its group, only its new owner reads it.
            let mode = if owned {
                st.st_mode & 0o777
            } else {
                st.st_mode & 0o700
            };
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        file.sync_all()
    })();
    drop(file);
    let remove_temp = || {
        // SAFETY: `dir` is an open folder and `temp` a valid NUL-terminated string; removes
        // only the file made here.
        unsafe { libc::unlinkat(dir.as_raw_fd(), temp.as_ptr(), 0) };
    };
    if let Err(e) = written {
        remove_temp();
        return Err(fail(e));
    }
    // The owner or group could not be kept: the file itself is written, keeping both.
    if let (false, Some(st)) = (owned, &single) {
        remove_temp();
        return in_place(st);
    }
    // SAFETY: `dir` is an open folder; `temp` and `name` are valid NUL-terminated strings.
    let renamed = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            temp.as_ptr(),
            dir.as_raw_fd(),
            name.as_ptr(),
        )
    };
    if renamed != 0 {
        let e = std::io::Error::last_os_error();
        remove_temp();
        // Only a refused replace may fall back to writing in place.
        return refused(e);
    }
    Ok(())
}

/// Why [`read_unasked`] read nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnaskedRead {
    /// The read must ask ([`must_ask`]): `target` (where the path leads) is outside the folder
    /// (`outside`), or is a sensitive file or one with a second hard link inside it.
    MustAsk { target: PathBuf, outside: bool },
    /// The file could not be read: a sentence naming the path.
    Failed(String),
}

/// Reads the file `path` names (absolute, or relative to the folder) as a read-only call that
/// may run without asking, at most `max` bytes, judged and opened as the Local agent's own reads
/// are: resolved once ([`target`]), refused when it [`must_ask`], then opened inside the pinned
/// folder one component at a time without following a link ([`open_inside`]), without
/// blocking, and read only when it is a regular file with one link. Returns where it led and
/// its bytes. A link inside the folder is judged, and read, where it leads.
pub fn read_unasked(
    ws: &Workspace,
    path: &str,
    max: u64,
) -> Result<(PathBuf, Vec<u8>), UnaskedRead> {
    let input = serde_json::json!({ "file_path": path });
    let shown = absolute(&ws.cwd, path);
    let Some(judged) = target(ws, Tool::ReadFile, &input) else {
        return Err(UnaskedRead::Failed(format!(
            "{} leads through a link that names nothing; nothing was read",
            shown.display()
        )));
    };
    if must_ask(ws, Tool::ReadFile, Some(&judged)) {
        let outside = !judged.starts_with(&ws.root);
        return Err(UnaskedRead::MustAsk {
            target: judged,
            outside,
        });
    }
    let fd = open_for_read(ws, &shown, &judged, libc::O_RDONLY | libc::O_NONBLOCK)
        .map_err(UnaskedRead::Failed)?;
    let meta = std::fs::File::from(
        fd.try_clone()
            .map_err(|e| UnaskedRead::Failed(e.to_string()))?,
    )
    .metadata()
    .map_err(|e| UnaskedRead::Failed(format!("Cannot read {}: {e}", shown.display())))?;
    if meta.is_dir() {
        return Err(UnaskedRead::Failed(format!(
            "{} is a folder, not a file",
            shown.display()
        )));
    }
    if hard_linked(&meta) {
        return Err(UnaskedRead::Failed(format!(
            "{} has another hard link now; nothing was read",
            shown.display()
        )));
    }
    let bytes = read_open_bytes(fd, &shown, max).map_err(UnaskedRead::Failed)?;
    Ok((judged, bytes))
}

/// `approved`: the read was allowed past the folder, so a second hard link does not refuse it.
fn read_file(
    input: &Value,
    ws: &Workspace,
    approved: bool,
    path: &Path,
    target: &Path,
) -> Result<String, String> {
    let fd = open_for_read(ws, path, target, libc::O_RDONLY | libc::O_NONBLOCK)?;
    if !approved {
        let file = std::fs::File::from(fd.try_clone().map_err(|e| e.to_string())?);
        if file.metadata().is_ok_and(|m| hard_linked(&m)) {
            return Err(format!(
                "{} has another hard link now; nothing was read",
                path.display()
            ));
        }
    }
    let content = read_open(fd, path, MAX_READ_BYTES)?;
    let offset = input
        .get("offset")
        .and_then(Value::as_u64)
        .map_or(1, |o| o.max(1) as usize);
    let limit = input
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_READ_LINES, |l| l.max(1) as usize);
    let total = content.lines().count();
    // The model picks both: neither may overflow, whatever it sends.
    let start = (offset - 1).min(total);
    let end = start.saturating_add(limit).min(total);
    let mut out: String = content
        .lines()
        .enumerate()
        .skip(start)
        .take(end - start)
        .map(|(i, line)| format!("{:>6}\t{line}\n", i + 1))
        .collect();
    if end < total {
        out.push_str(&format!(
            "… {} more lines (read on with offset {})\n",
            total - end,
            end + 1
        ));
    }
    if out.is_empty() {
        out = "(empty)".to_owned();
    }
    Ok(out)
}

fn list_dir(ws: &Workspace, path: &Path, target: &Path) -> Result<String, String> {
    let dir = open_for_read(ws, path, target, libc::O_DIRECTORY | libc::O_RDONLY)?;
    let entries = entries_of(&dir).map_err(|e| format!("Cannot list {}: {e}", path.display()))?;
    let mut names: Vec<String> = entries
        .into_iter()
        .map(|(name, kind)| {
            let name = name.to_string_lossy().into_owned();
            if kind == Kind::Folder {
                format!("{name}/")
            } else {
                name
            }
        })
        .collect();
    names.sort();
    let more = names.len().saturating_sub(MAX_LIST);
    names.truncate(MAX_LIST);
    let mut out = names.join("\n");
    if more > 0 {
        out.push_str(&format!("\n… {more} more entries"));
    }
    Ok(if out.is_empty() {
        "(empty folder)".to_owned()
    } else {
        out
    })
}

/// Walks the folder a search names (bound to the thread's folder when inside it, see
/// [`open_for_read`]) from open folders only, never following a link. Whether or not it was
/// approved, it never reads a sensitive file, a file with a second hard link, nor a home's
/// dotfiles: inside the thread's folder as [`Workspace::sensitive`] judges them (with names
/// below the search's root, and home's dotfiles when the search starts at a home or above);
/// outside it, by the whole resolved path, wherever the search started. A read by name, which
/// asks, is the way to see one. A folder is opened only when its turn comes, so the open
/// folders never outnumber the depth; what could not be opened or read is counted and said.
fn search(
    input: &Value,
    ws: &Workspace,
    root: &Path,
    real_root: &Path,
    cancel: &AtomicBool,
) -> Result<String, String> {
    use std::rc::Rc;
    let pattern = text(input, "pattern")?;
    if pattern.is_empty() {
        return Err("pattern is empty".to_owned());
    }
    let skipped = |rel: &Path| {
        let real = real_root.join(rel);
        if real.starts_with(&ws.root) {
            return agent_core::sensitive::names_sensitive(&lowered(rel))
                || ws.sensitive(&real)
                || ws.home_dotfile(real_root, &real);
        }
        agent_core::sensitive::names_sensitive(&lowered(&real))
            || if ws.homes.is_empty() {
                lowered(&real).iter().any(|n| n.starts_with('.'))
            } else {
                ws.homes.iter().any(|home| {
                    real.strip_prefix(home).is_ok_and(|rel| {
                        lowered(rel)
                            .into_iter()
                            .next()
                            .is_some_and(|first| first.starts_with('.'))
                    })
                })
            }
    };
    let listed = |dir: &OwnedFd| -> std::io::Result<Vec<(std::ffi::OsString, Kind)>> {
        let mut entries = entries_of(dir)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(entries)
    };
    let top = Rc::new(open_for_read(
        ws,
        root,
        real_root,
        libc::O_DIRECTORY | libc::O_RDONLY,
    )?);
    // Its own folder unreadable is an error, never an empty result.
    let top_entries = listed(&top).map_err(|e| format!("Cannot list {}: {e}", root.display()))?;
    let mut matches = Vec::new();
    let mut unread = 0usize;
    let mut withheld = 0usize;
    let mut more = false;
    // Folders to visit: the open folder they are in, their name, and where they are.
    let mut stack: Vec<(Rc<OwnedFd>, std::ffi::OsString, PathBuf)> = Vec::new();
    let mut current = Some((top, PathBuf::new(), top_entries));
    'walk: loop {
        let (dir, dir_rel, entries) = match current.take() {
            Some(next) => next,
            None => {
                let Some((parent, name, rel)) = stack.pop() else {
                    break;
                };
                let flags = libc::O_DIRECTORY | libc::O_RDONLY | libc::O_NOFOLLOW;
                let opened = cstring(&name)
                    .ok()
                    .and_then(|c| open_at(Some(&parent), &c, flags, 0).ok());
                let Some(sub) = opened else {
                    unread += 1;
                    continue;
                };
                let Ok(entries) = listed(&sub) else {
                    unread += 1;
                    continue;
                };
                (Rc::new(sub), rel, entries)
            }
        };
        let mut folders = Vec::new();
        for (name, kind) in entries {
            if cancel.load(Ordering::Relaxed) {
                return Err("Stopped by the user.".to_owned());
            }
            let rel = dir_rel.join(&name);
            // Generated trees go unremarked; anything else withheld is counted and said.
            if kind == Kind::Folder && SKIPPED_DIRS.iter().any(|s| name == *s) {
                continue;
            }
            if skipped(&rel) {
                withheld += 1;
                continue;
            }
            // Not followed: a link, a pipe or a device is never read.
            match kind {
                Kind::Folder => {
                    folders.push((dir.clone(), name, rel));
                    continue;
                }
                Kind::Other => continue,
                Kind::File => {}
            }
            // Opened in its folder without following a link or blocking, read only if still a
            // regular file with no second hard link.
            let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW;
            let Some(fd) = cstring(&name)
                .ok()
                .and_then(|c| open_at(Some(&dir), &c, flags, 0).ok())
            else {
                unread += 1;
                continue;
            };
            let Ok(meta) = fd
                .try_clone()
                .and_then(|f| std::fs::File::from(f).metadata())
            else {
                unread += 1;
                continue;
            };
            if hard_linked(&meta) {
                withheld += 1;
                continue;
            }
            let path = root.join(&rel);
            // Too large, or no longer a regular file: not searched, and said so.
            let Ok(content) = read_open(fd, &path, MAX_SEARCH_FILE) else {
                unread += 1;
                continue;
            };
            if content.bytes().take(8192).any(|b| b == 0) {
                continue; // binary
            }
            let shown = rel.display().to_string();
            for (i, line) in content.lines().enumerate() {
                if line.contains(pattern) {
                    if matches.len() == MAX_MATCHES {
                        more = true;
                        break 'walk;
                    }
                    let line: String = line.trim().chars().take(MAX_MATCH_LINE).collect();
                    matches.push(format!("{shown}:{}: {line}", i + 1));
                }
            }
        }
        // Visited in name order: the stack takes the last first.
        stack.extend(folders.into_iter().rev());
    }
    let mut out = if matches.is_empty() {
        format!("No line contains {pattern:?}.")
    } else {
        matches.join("\n")
    };
    if more {
        out.push_str(&format!(
            "\n… more than {MAX_MATCHES} matches; narrow the search"
        ));
    }
    if unread > 0 {
        out.push_str(&format!(
            "\n… {unread} folders or files could not be opened or read whole (over {} MB), so \
             the search is incomplete",
            MAX_SEARCH_FILE / (1024 * 1024)
        ));
    }
    if withheld > 0 {
        out.push_str(&format!(
            "\n… {withheld} sensitive or hard-linked files or folders were not searched; read \
             one by name to see it (that asks first)"
        ));
    }
    Ok(out)
}

fn write_file(
    input: &Value,
    ws: &Workspace,
    may_leave: bool,
    path: &Path,
    target: &Path,
) -> Result<String, String> {
    let content = text(input, "content")?;
    let (dir, name) = write_target(ws, path, target, may_leave, true)?;
    write_at(&dir, &name, path, content, may_leave)?;
    Ok(format!(
        "Wrote {} bytes to {}",
        content.len(),
        path.display()
    ))
}

fn edit_file(
    input: &Value,
    ws: &Workspace,
    may_leave: bool,
    path: &Path,
    target: &Path,
) -> Result<String, String> {
    let old = text(input, "old_string")?;
    let new = text(input, "new_string")?;
    if old.is_empty() {
        return Err("old_string is empty; use write_file to create a file".to_owned());
    }
    if old == new {
        return Err("old_string and new_string are the same".to_owned());
    }
    // Read and written through the same folder, opened without following links.
    let (dir, name) = write_target(ws, path, target, may_leave, false)?;
    let fd = open_at(
        Some(&dir),
        &name,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW,
        0,
    )
    .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    // Edited as text only when it is text: a lossy reading would rewrite every other byte.
    let content = String::from_utf8(read_open_bytes(fd, path, MAX_READ_BYTES)?).map_err(|_| {
        format!(
            "{} is not UTF-8 text, so it cannot be edited; nothing was changed",
            path.display()
        )
    })?;
    let count = content.matches(old).count();
    let all = input
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if count == 0 {
        return Err(format!("old_string is not in {}", path.display()));
    }
    if count > 1 && !all {
        let file = path.display();
        return Err(format!(
            "old_string occurs {count} times in {file}; add context to make it unique \
             or set replace_all"
        ));
    }
    let edited = if all {
        content.replace(old, new)
    } else {
        content.replacen(old, new, 1)
    };
    write_at(&dir, &name, path, &edited, may_leave)?;
    let replaced = if all { count } else { 1 };
    Ok(format!(
        "Edited {} ({replaced} replacement{})",
        path.display(),
        if replaced == 1 { "" } else { "s" }
    ))
}

/// Runs a command line with `sh -c` in `cwd`, in a process group of its own so a timeout or a
/// Stop (`cancel`) ends it and everything it started. Each output is kept up to
/// [`MAX_COMMAND_OUTPUT`]; past that it is read and dropped, so the command never blocks on a
/// full pipe and never fills memory.
fn run_command(input: &Value, ws: &Workspace, cancel: &AtomicBool) -> Result<String, String> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::Instant;
    let command = text(input, "command")?;
    if command.trim().is_empty() {
        return Err("command is empty".to_owned());
    }
    let secs = input
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_COMMAND_SECS, |s| s.clamp(1, MAX_COMMAND_SECS));
    let folder = ws.folder.as_raw_fd();
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // SAFETY: only `fchdir`, async-signal-safe, between fork and exec; `folder` stays open in
    // the child until exec (it closes there: the descriptor is close-on-exec). It runs in the
    // folder opened when the agent started, never wherever its path leads now.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fchdir(folder) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not run the command: {e}"))?;
    let group = child.id() as libc::pid_t;
    // Each pipe drains on its own thread into a shared, capped buffer and says when it ended.
    // The result never waits on them past a short grace: a descendant that left the group
    // (`setsid`) and kept a pipe open would otherwise hold the call open forever. The drains poll
    // in short slices and stop once the call returns (`stop`), closing their end of the pipe, so
    // nothing is left behind either.
    type Drained = (
        std::sync::Arc<std::sync::Mutex<(Vec<u8>, usize)>>,
        std::sync::mpsc::Receiver<()>,
    );
    struct StopOnDrop(std::sync::Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let _stop_on_return = StopOnDrop(stop.clone());
    let drain = |pipe: Option<(Box<dyn Read + Send>, libc::c_int)>| -> Drained {
        let buffer = std::sync::Arc::new(std::sync::Mutex::new((Vec::new(), 0usize)));
        let (done, finished) = std::sync::mpsc::channel();
        let (sink, stop) = (buffer.clone(), stop.clone());
        std::thread::spawn(move || {
            if let Some((mut pipe, fd)) = pipe {
                let mut chunk = [0u8; 8192];
                while !stop.load(Ordering::Relaxed) {
                    let mut ready = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: a valid pollfd; `fd` stays open while `pipe` (owned here) lives.
                    match unsafe { libc::poll(&mut ready, 1, 100) } {
                        0 => continue,
                        n if n < 0 => {
                            if std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::Interrupted
                            {
                                continue;
                            }
                            break;
                        }
                        _ => {}
                    }
                    match pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut held) = sink.lock() {
                                let room = MAX_COMMAND_OUTPUT.saturating_sub(held.0.len());
                                held.0.extend_from_slice(&chunk[..n.min(room)]);
                                held.1 += n.saturating_sub(room);
                            }
                        }
                    }
                }
            }
            let _ = done.send(());
        });
        (buffer, finished)
    };
    let collect = |(buffer, finished): Drained, until: std::time::Instant| -> (Vec<u8>, usize) {
        let _ = finished.recv_timeout(until.saturating_duration_since(std::time::Instant::now()));
        buffer
            .lock()
            .map(|held| (held.0.clone(), held.1))
            .unwrap_or_default()
    };
    let stdout = drain(child.stdout.take().map(|p| {
        let fd = p.as_raw_fd();
        (Box::new(p) as Box<dyn Read + Send>, fd)
    }));
    let stderr = drain(child.stderr.take().map(|p| {
        let fd = p.as_raw_fd();
        (Box::new(p) as Box<dyn Read + Send>, fd)
    }));
    let kill_group = || {
        // SAFETY: killpg with the group this child leads; at worst it names no process.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    };
    // Whether the shell has exited, left unreaped: its pid, and so the group's id, stays taken
    // until it is reaped, so `kill_group` can never reach a group that reused the id.
    let exited = || -> std::io::Result<bool> {
        // SAFETY: an all-zero siginfo_t is a valid value for waitid to fill.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `group` is this child's pid; WNOHANG never blocks, WNOWAIT reaps nothing.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                group as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: waitid filled `info`; si_pid is 0 when the child has not exited.
        Ok(unsafe { info.si_pid() } != 0)
    };
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match exited() {
            Ok(true) => break,
            Ok(false) if cancel.load(Ordering::Relaxed) => {
                kill_group();
                let _ = child.wait();
                return Err("Stopped by the user.".to_owned());
            }
            Ok(false) if Instant::now() >= deadline => {
                kill_group();
                let _ = child.wait();
                return Err(format!(
                    "The command did not finish within {secs}s and was ended."
                ));
            }
            Ok(false) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // Reaped by someone else: its id may be another process's group already.
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                let _ = child.wait();
                return Err(format!("Could not wait for the command: {e}"));
            }
            Err(e) => {
                kill_group();
                let _ = child.wait();
                return Err(format!("Could not wait for the command: {e}"));
            }
        }
    }
    // A background job it left in its group would keep the drains reading: end the group while
    // the shell still holds its id, then reap it and take what the pipes gave within a short
    // grace.
    kill_group();
    let status = child
        .wait()
        .map_err(|e| format!("Could not wait for the command: {e}"))?;
    let grace = Instant::now() + Duration::from_millis(500);
    let (out, out_dropped) = collect(stdout, grace);
    let (err, err_dropped) = collect(stderr, grace);
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if out_dropped > 0 {
        text.push_str(&format!("\n… {out_dropped} more bytes of output not kept"));
    }
    let err_text = String::from_utf8_lossy(&err);
    if !err_text.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err_text);
        if err_dropped > 0 {
            text.push_str(&format!("\n… {err_dropped} more bytes of errors not kept"));
        }
    }
    match status.code() {
        Some(0) => {}
        Some(code) => text.push_str(&format!("\n(exit code {code})")),
        None => text.push_str("\n(ended by a signal)"),
    }
    Ok(if text.trim().is_empty() {
        "(no output)".to_owned()
    } else {
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn ws(cwd: &Path) -> Workspace {
        Workspace::open(cwd).expect("workspace")
    }

    /// The note a search ends with when it withheld `n` files or folders.
    fn withheld(n: usize) -> String {
        format!(
            "\n… {n} sensitive or hard-linked files or folders were not searched; read one by \
             name to see it (that asks first)"
        )
    }

    /// [`run`] with no Stop, and no write outside approved.
    fn go(tool: Tool, input: &Value, cwd: &Path) -> Result<String, String> {
        run(tool, input, &ws(cwd), false, &AtomicBool::new(false))
    }

    #[test]
    fn the_thread_folder_replaced_by_a_link_never_moves_a_write_or_a_command() {
        let parent = dir();
        let cwd = parent.path().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let pinned = ws(&cwd);
        let outside = dir();
        // Judged inside, then the whole folder renamed and its path made a link out.
        assert!(inside(&pinned, "x.txt"));
        std::fs::rename(&cwd, parent.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &cwd).unwrap();
        let err = run(
            Tool::WriteFile,
            &json!({"file_path": "x.txt", "content": "x"}),
            &pinned,
            false,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("nothing was written"), "{err}");
        assert!(!outside.path().join("x.txt").exists());
        assert!(!inside(&pinned, "x.txt"), "it now leads outside: it asks");
        // A command still runs in the folder that was pinned.
        run(
            Tool::RunCommand,
            &json!({"command": "touch made"}),
            &pinned,
            false,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(parent.path().join("moved/made").exists());
        assert!(!outside.path().join("made").exists());
    }

    #[test]
    fn a_write_to_a_pipe_is_refused_at_once_and_truncates_nothing_first() {
        let d = dir();
        let fifo = d.path().join("pipe");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path string; makes a FIFO in the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        let err = go(
            Tool::WriteFile,
            &json!({"file_path": "pipe", "content": "x"}),
            d.path(),
        )
        .unwrap_err();
        assert!(
            err.contains("Cannot write") || err.contains("not a regular file"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "never waits for a reader"
        );
    }

    #[test]
    fn a_folder_swapped_for_a_link_after_the_check_never_redirects_a_write() {
        let d = dir();
        let cwd = d.path();
        let outside = dir();
        std::fs::create_dir(cwd.join("sub")).unwrap();
        // Judged inside (no approval needed), then swapped while the card was open.
        assert!(inside(&ws(cwd), "sub/x.txt"));
        std::fs::remove_dir(cwd.join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.path(), cwd.join("sub")).unwrap();
        let err = go(
            Tool::WriteFile,
            &json!({"file_path": "sub/x.txt", "content": "x"}),
            cwd,
        )
        .unwrap_err();
        assert!(err.contains("nothing was written"), "{err}");
        assert!(!outside.path().join("x.txt").exists());
        // The same for an edit.
        std::fs::write(outside.path().join("y.txt"), "old").unwrap();
        let err = go(
            Tool::EditFile,
            &json!({"file_path": "sub/y.txt", "old_string": "old", "new_string": "new"}),
            cwd,
        )
        .unwrap_err();
        assert!(err.contains("nothing was written"), "{err}");
        assert_eq!(
            std::fs::read_to_string(outside.path().join("y.txt")).unwrap(),
            "old"
        );
        // An approved write outside goes where it was shown to go.
        let target = outside.path().join("approved.txt");
        run(
            Tool::WriteFile,
            &json!({"file_path": target.to_str().unwrap(), "content": "ok"}),
            &ws(cwd),
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(target).unwrap(), "ok");
    }

    #[test]
    fn a_pipe_never_blocks_a_read_or_a_search_and_a_stop_ends_a_search() {
        let d = dir();
        let fifo = d.path().join("pipe");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path string; makes a FIFO in the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        std::fs::write(d.path().join("a.rs"), "needle\n").unwrap();
        let err = go(Tool::ReadFile, &json!({"file_path": "pipe"}), d.path()).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        let found = go(Tool::Search, &json!({"pattern": "needle"}), d.path()).unwrap();
        assert_eq!(found, "a.rs:1: needle");
        let stopped = run(
            Tool::Search,
            &json!({"pattern": "needle"}),
            &ws(d.path()),
            false,
            &AtomicBool::new(true),
        );
        assert_eq!(stopped.unwrap_err(), "Stopped by the user.");
    }

    #[test]
    fn a_descendant_that_leaves_the_group_never_holds_the_result() {
        let d = dir();
        let started = std::time::Instant::now();
        let out = go(
            Tool::RunCommand,
            &json!({"command": "setsid sleep 20 & echo done"}),
            d.path(),
        )
        .unwrap();
        assert!(out.contains("done"), "{out}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_link_to_nothing_or_a_device_or_a_write_through_a_link_is_refused() {
        let d = dir();
        let cwd = d.path();
        let other = dir();
        // A dangling link to a file not made yet, in a folder outside: outside, so it asks.
        std::os::unix::fs::symlink(other.path().join("absent"), cwd.join("dangling")).unwrap();
        assert!(!inside(&ws(cwd), "dangling"));
        assert!(!inside(&ws(cwd), "dangling/below"));
        // Even approved, a write never follows a link at its last component.
        let err = go(
            Tool::WriteFile,
            &json!({"file_path": "dangling", "content": "x"}),
            cwd,
        )
        .unwrap_err();
        assert!(err.contains("nothing was written"), "{err}");
        assert!(!other.path().join("absent").exists());
        // A device is not read, whatever its size says, even approved.
        let err = run(
            Tool::ReadFile,
            &json!({"file_path": "/dev/zero"}),
            &ws(cwd),
            true,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        assert!(
            Workspace::open(Path::new("/no/such/folder")).is_err(),
            "an unresolvable folder"
        );
    }

    #[test]
    fn a_flooding_command_is_capped_and_a_stop_ends_its_whole_group() {
        let d = dir();
        let out = go(
            Tool::RunCommand,
            &json!({"command": "head -c 600000 /dev/zero | tr '\\0' a"}),
            d.path(),
        )
        .unwrap();
        assert!(out.len() < MAX_COMMAND_OUTPUT + 200, "{}", out.len());
        assert!(out.contains("more bytes of output not kept"));
        // A child left running in the background is ended with its shell.
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let cwd = d.path().to_path_buf();
        let started = std::time::Instant::now();
        let worker = std::thread::spawn(move || {
            run(
                Tool::RunCommand,
                &json!({"command": "sleep 30 & sleep 30; touch late"}),
                &ws(&cwd),
                false,
                &stop,
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        cancel.store(true, Ordering::Relaxed);
        let result = worker.join().unwrap();
        assert_eq!(result.unwrap_err(), "Stopped by the user.");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(!d.path().join("late").exists());
    }

    #[test]
    fn paths_resolve_against_the_folder_and_links_out_are_outside() {
        let d = dir();
        let cwd = d.path();
        std::fs::create_dir(cwd.join("src")).unwrap();
        assert!(inside(&ws(cwd), "src/new.rs"), "a file not made yet");
        assert!(inside(&ws(cwd), "./a/../b.rs"));
        assert!(!inside(&ws(cwd), "../escape.rs"));
        assert!(!inside(&ws(cwd), "/etc/passwd"));
        let other = dir();
        std::os::unix::fs::symlink(other.path(), cwd.join("link")).unwrap();
        assert!(!inside(&ws(cwd), "link/x.rs"), "a link out of the folder");
        assert_eq!(
            absolute(Path::new("/w"), "a/./b/../c"),
            PathBuf::from("/w/a/c")
        );
    }

    #[test]
    fn read_numbers_lines_and_pages() {
        let d = dir();
        std::fs::write(d.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let out = go(Tool::ReadFile, &json!({"file_path": "a.txt"}), d.path()).unwrap();
        assert_eq!(out, "     1\tone\n     2\ttwo\n     3\tthree\n");
        let page = go(
            Tool::ReadFile,
            &json!({"file_path": "a.txt", "offset": 2, "limit": 1}),
            d.path(),
        )
        .unwrap();
        assert!(page.starts_with("     2\ttwo\n"));
        assert!(page.contains("1 more lines (read on with offset 3)"));
        assert!(go(Tool::ReadFile, &json!({"file_path": "nope"}), d.path()).is_err());
        assert!(go(Tool::ReadFile, &json!({}), d.path()).is_err());
    }

    #[test]
    fn paging_never_overflows_whatever_the_model_sends() {
        let d = dir();
        std::fs::write(d.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let read = |offset: u64, limit: u64| {
            go(
                Tool::ReadFile,
                &json!({"file_path": "a.txt", "offset": offset, "limit": limit}),
                d.path(),
            )
            .unwrap()
        };
        assert_eq!(read(u64::MAX, 1), "(empty)");
        assert_eq!(read(u64::MAX, u64::MAX), "(empty)");
        assert_eq!(read(4, 10), "(empty)", "just past the end");
        assert_eq!(read(3, u64::MAX), "     3\tthree\n");
        assert_eq!(
            read(1, 2),
            "     1\tone\n     2\ttwo\n… 1 more lines (read on with offset 3)\n"
        );
    }

    #[test]
    fn a_read_past_the_folder_or_of_a_sensitive_file_must_ask() {
        let d = dir();
        let cwd = d.path();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::write(cwd.join("src/a.rs"), "needle\n").unwrap();
        std::fs::write(cwd.join(".envrc"), "export KEY=needle\n").unwrap();
        let other = dir();
        std::os::unix::fs::symlink(other.path(), cwd.join("link")).unwrap();
        let home_elsewhere = dir();
        let pinned = Workspace::open_with_home(cwd, Some(home_elsewhere.path())).unwrap();
        let read = |p: &str| read_must_ask(&pinned, Tool::ReadFile, &json!({"file_path": p}));
        assert!(!read("src/a.rs"));
        assert!(!read("src/not-yet.rs"));
        assert!(read("/etc/hostname"), "outside");
        assert!(read("../x"), "outside by name");
        assert!(read("link/x"), "a link out");
        assert!(
            read(".git/config") && read(".envrc") && read("AGENTS.md"),
            "sensitive"
        );
        assert!(
            read_must_ask(&pinned, Tool::ReadFile, &json!({})),
            "no path"
        );
        assert!(!read_must_ask(
            &pinned,
            Tool::ListDir,
            &json!({"path": "."})
        ));
        assert!(read_must_ask(&pinned, Tool::ListDir, &json!({"path": "/"})));
        assert!(!read_must_ask(
            &pinned,
            Tool::Search,
            &json!({"pattern": "x"})
        ));

        // Unapproved, a read that must ask is refused even if the gate was passed somehow;
        // approved, it runs.
        let unapproved = |input: &Value| {
            run(
                Tool::ReadFile,
                input,
                &pinned,
                false,
                &AtomicBool::new(false),
            )
        };
        let outside = other.path().join("o.txt");
        std::fs::write(&outside, "secret\n").unwrap();
        let input = json!({"file_path": outside.to_str().unwrap()});
        assert!(unapproved(&input).unwrap_err().contains("nothing was read"));
        let approved = run(
            Tool::ReadFile,
            &input,
            &pinned,
            true,
            &AtomicBool::new(false),
        );
        assert!(approved.unwrap().contains("secret"));

        // A search skips sensitive files, approved or not: a read by name is the way to one.
        let search = |approved: bool| {
            run(
                Tool::Search,
                &json!({"pattern": "needle"}),
                &pinned,
                approved,
                &AtomicBool::new(false),
            )
            .unwrap()
        };
        assert_eq!(search(false), format!("src/a.rs:1: needle{}", withheld(1)));
        assert_eq!(search(true), format!("src/a.rs:1: needle{}", withheld(1)));
    }

    #[test]
    fn links_are_judged_where_they_lead_and_a_search_never_follows_one() {
        let d = dir();
        let cwd = d.path();
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::write(cwd.join(".git/config"), "needle\n").unwrap();
        std::fs::write(cwd.join("src/a.rs"), "needle\n").unwrap();
        let other = dir();
        std::fs::write(other.path().join("far.rs"), "needle\n").unwrap();
        let link = |to: &Path, name: &str| std::os::unix::fs::symlink(to, cwd.join(name)).unwrap();
        link(&cwd.join(".git/config"), "notes");
        link(&cwd.join("src/a.rs"), ".envrc");
        link(other.path(), "out");
        let home_elsewhere = dir();
        let pinned = Workspace::open_with_home(cwd, Some(home_elsewhere.path())).unwrap();
        let read = |p: &str| read_must_ask(&pinned, Tool::ReadFile, &json!({"file_path": p}));
        assert!(read("notes"), "a link to a sensitive file inside asks");
        assert!(
            !read(".envrc"),
            "a link named like one, to an ordinary file, does not"
        );
        let list = |p: &str| read_must_ask(&pinned, Tool::ListDir, &json!({"path": p}));
        assert!(list(".git") && list("out"));
        assert!(read_must_ask(
            &pinned,
            Tool::Search,
            &json!({"pattern": "needle", "path": "out"})
        ));
        let found = run(
            Tool::Search,
            &json!({"pattern": "needle"}),
            &pinned,
            false,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            found,
            format!("src/a.rs:1: needle{}", withheld(1)),
            "no link is followed"
        );
    }

    #[test]
    fn a_hard_linked_file_asks_and_an_unapproved_read_of_one_is_refused() {
        let d = dir();
        let other = dir();
        let secret = other.path().join("credentials");
        std::fs::write(&secret, "private\n").unwrap();
        // Same filesystem: both are temp folders.
        if std::fs::hard_link(&secret, d.path().join("innocent.txt")).is_err() {
            return;
        }
        let pinned = Workspace::open_with_home(d.path(), None).unwrap();
        let input = json!({"file_path": "innocent.txt"});
        assert!(read_must_ask(&pinned, Tool::ReadFile, &input));
        let err = run(
            Tool::ReadFile,
            &input,
            &pinned,
            false,
            &AtomicBool::new(false),
        );
        assert!(err.unwrap_err().contains("nothing was read"));
        let searched = run(
            Tool::Search,
            &json!({"pattern": "private"}),
            &pinned,
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(searched.starts_with("No line contains"), "{searched}");
        let approved = run(
            Tool::ReadFile,
            &input,
            &pinned,
            true,
            &AtomicBool::new(false),
        );
        assert!(approved.unwrap().contains("private"));
    }

    /// Whether a write of `path` must ask, as the runner judges it.
    fn write_asks(ws: &Workspace, path: &str) -> bool {
        let input = json!({"file_path": path, "content": ""});
        must_ask(
            ws,
            Tool::WriteFile,
            target(ws, Tool::WriteFile, &input).as_deref(),
        )
    }

    #[test]
    fn a_write_of_a_sensitive_file_or_a_home_dotfile_asks() {
        let root = dir();
        let home = root.path().join("home");
        let project = home.join("projects/x");
        std::fs::create_dir_all(project.join(".git/hooks")).unwrap();
        let pinned = Workspace::open_with_home(&project, Some(&home)).unwrap();
        for path in [
            ".git/hooks/pre-commit",
            ".envrc",
            ".vscode/tasks.json",
            "AGENTS.md",
            "sub/CLAUDE.md",
            ".github/workflows/ci.yml",
        ] {
            assert!(write_asks(&pinned, path), "{path}");
        }
        for path in ["src/main.rs", ".gitignore", "README.md"] {
            assert!(!write_asks(&pinned, path), "{path}");
        }
        // The folder is the home, or above it: the home's dotfiles ask, the rest does not.
        for cwd in [home.clone(), root.path().to_owned()] {
            let pinned = Workspace::open_with_home(&cwd, Some(&home)).unwrap();
            let at = |rel: &str| home.join(rel).to_string_lossy().into_owned();
            assert!(write_asks(&pinned, &at(".bashrc")), "{cwd:?}");
            assert!(write_asks(&pinned, &at(".config/autostart/x")), "{cwd:?}");
            assert!(!write_asks(&pinned, &at("projects/x/a.rs")), "{cwd:?}");
        }
        // Unasked, a write to one is refused, whatever the gate said.
        let err = go(
            Tool::WriteFile,
            &json!({"file_path": ".git/hooks/pre-commit", "content": "x"}),
            &project,
        )
        .unwrap_err();
        assert!(err.contains("nothing was written"), "{err}");
        assert!(!project.join(".git/hooks/pre-commit").exists());
    }

    #[test]
    fn creating_or_changing_an_override_instruction_file_asks() {
        let root = dir();
        let pinned = Workspace::open_with_home(root.path(), None).unwrap();
        for path in ["AGENTS.override.md", "sub/AGENTS.override.md"] {
            assert!(write_asks(&pinned, path), "creating {path}");
            let file = root.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "old").unwrap();
            assert!(write_asks(&pinned, path), "changing {path}");
        }
    }

    #[test]
    fn a_write_of_a_hard_linked_file_asks_and_an_unapproved_one_is_refused() {
        let d = dir();
        let other = dir();
        let shared = other.path().join("shared");
        std::fs::write(&shared, "old").unwrap();
        if std::fs::hard_link(&shared, d.path().join("f.txt")).is_err() {
            return;
        }
        let pinned = ws(d.path());
        assert!(write_asks(&pinned, "f.txt"));
        let input = json!({"file_path": "f.txt", "content": "new"});
        let err = run(
            Tool::WriteFile,
            &input,
            &pinned,
            false,
            &AtomicBool::new(false),
        );
        assert!(err.unwrap_err().contains("nothing was written"));
        // Judged before the second link was made: still refused when it runs.
        std::fs::write(d.path().join("g.txt"), "old").unwrap();
        let input = json!({"file_path": "g.txt", "content": "new"});
        let judged = target(&pinned, Tool::WriteFile, &input);
        assert!(!must_ask(&pinned, Tool::WriteFile, judged.as_deref()));
        std::fs::hard_link(d.path().join("g.txt"), other.path().join("g2")).unwrap();
        let err = run_judged(
            Tool::WriteFile,
            &input,
            &pinned,
            false,
            judged.as_deref(),
            &AtomicBool::new(false),
        );
        assert!(err.unwrap_err().contains("hard link"));
        assert_eq!(
            std::fs::read_to_string(other.path().join("g2")).unwrap(),
            "old"
        );
        // Approved, it is written.
        run(
            Tool::WriteFile,
            &input,
            &pinned,
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("g.txt")).unwrap(),
            "new"
        );
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "old");
    }

    #[test]
    fn a_path_that_leads_elsewhere_than_when_it_was_judged_is_refused() {
        let d = dir();
        let cwd = d.path();
        let first = dir();
        let second = dir();
        std::os::unix::fs::symlink(first.path(), cwd.join("l")).unwrap();
        let pinned = ws(cwd);
        // An approved write outside, shown leading to the first folder.
        let input = json!({"file_path": "l/x.txt", "content": "x"});
        let judged = target(&pinned, Tool::WriteFile, &input);
        assert_eq!(
            judged.as_deref(),
            Some(first.path().canonicalize().unwrap().join("x.txt").as_path())
        );
        std::fs::remove_file(cwd.join("l")).unwrap();
        std::os::unix::fs::symlink(second.path(), cwd.join("l")).unwrap();
        let err = run_judged(
            Tool::WriteFile,
            &input,
            &pinned,
            true,
            judged.as_deref(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("nothing was written"), "{err}");
        assert!(!second.path().join("x.txt").exists());
        assert!(!first.path().join("x.txt").exists());
        // An unapproved read judged at a plain file, then pointed at a sensitive one.
        std::fs::create_dir(cwd.join(".git")).unwrap();
        std::fs::write(cwd.join(".git/config"), "secret\n").unwrap();
        std::fs::write(cwd.join("plain.txt"), "plain\n").unwrap();
        std::os::unix::fs::symlink("plain.txt", cwd.join("a")).unwrap();
        let input = json!({"file_path": "a"});
        let judged = target(&pinned, Tool::ReadFile, &input);
        assert!(!must_ask(&pinned, Tool::ReadFile, judged.as_deref()));
        std::fs::remove_file(cwd.join("a")).unwrap();
        std::os::unix::fs::symlink(".git/config", cwd.join("a")).unwrap();
        let err = run_judged(
            Tool::ReadFile,
            &input,
            &pinned,
            false,
            judged.as_deref(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.contains("nothing was read"), "{err}");
        // An approved read outside is opened where it was judged to lead, never through a link.
        std::fs::write(first.path().join("r.txt"), "first\n").unwrap();
        std::fs::write(second.path().join("r.txt"), "second\n").unwrap();
        let input = json!({"file_path": "l/r.txt"});
        let judged = target(&pinned, Tool::ReadFile, &input);
        let read = run_judged(
            Tool::ReadFile,
            &input,
            &pinned,
            true,
            judged.as_deref(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(read.contains("second"), "{read}");
    }

    #[test]
    fn a_file_in_a_folder_that_cannot_be_written_is_written_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir();
        let locked = d.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let file = locked.join("f.txt");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = run(
            Tool::WriteFile,
            &json!({"file_path": "locked/f.txt", "content": "new"}),
            &ws(d.path()),
            true,
            &AtomicBool::new(false),
        );
        let names: Vec<_> = std::fs::read_dir(&locked)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(names, ["f.txt"], "no temporary file is left");
    }

    /// The open folder of `path`, and the stat of the file there.
    fn opened(path: &Path) -> (OwnedFd, CString, libc::stat) {
        let dir = open_at(
            None,
            &cstring(path.parent().unwrap().as_os_str()).unwrap(),
            libc::O_DIRECTORY | libc::O_RDONLY,
            0,
        )
        .unwrap();
        let name = cstring(path.file_name().unwrap()).unwrap();
        let st = stat_at(&dir, &name).unwrap();
        (dir, name, st)
    }

    #[test]
    fn an_in_place_write_opens_nothing_for_writing_before_it_is_checked() {
        let d = dir();
        let file = d.path().join("f.txt");
        std::fs::write(&file, "old").unwrap();
        let (folder, name, was) = opened(&file);
        // A pipe swapped in: never opened for writing, so nothing waits for a reader.
        std::fs::remove_file(&file).unwrap();
        let path = CString::new(file.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path string; makes a FIFO in the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        let err = write_in_place(&folder, &name, &was, "new").unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        // The same file, but no folder to reopen it through: refused, left as it was.
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "old").unwrap();
        let (folder, name, was) = opened(&file);
        let err = write_in_place_via(&folder, &name, &was, "new", "/no/such/proc").unwrap_err();
        assert!(err.to_string().contains("without /proc"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        write_in_place(&folder, &name, &was, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
    }

    #[test]
    fn a_file_whose_group_cannot_be_kept_is_written_in_place_or_left_unreadable_to_others() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let refuse = |_: &std::fs::File, _, _| Err(std::io::Error::from_raw_os_error(libc::EPERM));
        let d = dir();
        let file = d.path().join("f.txt");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let inode = std::fs::metadata(&file).unwrap().ino();
        let (folder, name, _) = opened(&file);
        write_at_with(&folder, &name, &file, "new", false, refuse).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(
            meta.ino(),
            inode,
            "written in place, keeping its owner and group"
        );
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        // With a second link it cannot be written in place: its replacement is the owner's alone.
        let other = d.path().join("g.txt");
        std::fs::hard_link(&file, &other).unwrap();
        write_at_with(&folder, &name, &file, "newer", true, refuse).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "new");
        let mut names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["f.txt", "g.txt"], "no temporary file is left");
    }

    #[test]
    fn a_temporary_file_says_whose_it_is_and_stays_short() {
        let short = temp_name(&CString::new("notes.md").unwrap());
        let short = short.to_str().unwrap();
        assert!(
            short.starts_with(".agent-terminal-write.notes.md."),
            "{short}"
        );
        assert!(short.ends_with(".tmp"), "{short}");
        assert_ne!(
            short,
            temp_name(&CString::new("notes.md").unwrap())
                .to_str()
                .unwrap()
        );
        let long = temp_name(&CString::new("x".repeat(255)).unwrap());
        assert!(long.as_bytes().len() < 255, "{}", long.as_bytes().len());
    }

    #[test]
    fn a_card_for_a_write_of_a_hard_linked_file_says_the_other_link_keeps_its_content() {
        let d = dir();
        let other = dir();
        std::fs::write(d.path().join("f.txt"), "old").unwrap();
        if std::fs::hard_link(d.path().join("f.txt"), other.path().join("g")).is_err() {
            return;
        }
        let pinned = ws(d.path());
        let input = json!({"file_path": "f.txt", "content": "new"});
        let judged = target(&pinned, Tool::WriteFile, &input);
        let note = card_note(&pinned, Tool::WriteFile, &input, judged.as_deref()).unwrap();
        assert!(note.contains("other link keeps the old content"));
        assert!(!note.contains("Leads to"));
        // A read of it, or a write of a file with one link, adds nothing.
        let read = json!({"file_path": "f.txt"});
        let judged = target(&pinned, Tool::ReadFile, &read);
        assert_eq!(
            card_note(&pinned, Tool::ReadFile, &read, judged.as_deref()),
            None
        );
        // Approved, only this name gets the new content, as the card said.
        run(
            Tool::WriteFile,
            &input,
            &pinned,
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(other.path().join("g")).unwrap(),
            "old"
        );
    }

    #[test]
    fn a_write_replaces_the_file_whole_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir();
        let file = d.path().join("f.sh");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
        // A reader that opened the file before keeps the whole old one: never a part.
        let mut before = std::fs::File::open(&file).unwrap();
        go(
            Tool::WriteFile,
            &json!({"file_path": "f.sh", "content": "new content"}),
            d.path(),
        )
        .unwrap();
        let mut old = String::new();
        before.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new content");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        go(
            Tool::EditFile,
            &json!({"file_path": "f.sh", "old_string": "new", "new_string": "edited"}),
            d.path(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "edited content");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        // No temporary file is left beside it, after a write or a refused one.
        std::fs::create_dir(d.path().join("folder")).unwrap();
        assert!(go(
            Tool::WriteFile,
            &json!({"file_path": "folder", "content": "x"}),
            d.path(),
        )
        .is_err());
        let mut names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["f.sh", "folder"]);
    }

    #[test]
    fn a_folder_swapped_for_a_link_after_the_check_never_redirects_a_read() {
        let d = dir();
        let cwd = d.path();
        std::fs::create_dir(cwd.join("sub")).unwrap();
        std::fs::write(cwd.join("sub/a.txt"), "inside\n").unwrap();
        let other = dir();
        std::fs::write(other.path().join("a.txt"), "outside\n").unwrap();
        let pinned = Workspace::open_with_home(cwd, None).unwrap();
        let target = resolved(&cwd.join("sub/a.txt")).unwrap();
        // Judged inside, then the folder on the way becomes a link out.
        std::fs::rename(cwd.join("sub"), cwd.join("moved")).unwrap();
        std::os::unix::fs::symlink(other.path(), cwd.join("sub")).unwrap();
        let opened = open_inside(&pinned, &target, libc::O_RDONLY).expect("inside");
        assert!(opened.is_err(), "the link is never followed");
    }

    #[test]
    fn an_approved_search_rooted_in_a_secret_folder_outside_reads_nothing_of_it() {
        let home = dir();
        std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
        std::fs::write(home.path().join(".ssh/id_ed25519"), "PRIVATE KEY\n").unwrap();
        let repo = dir();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        std::fs::write(
            repo.path().join(".git/config"),
            "url = https://PRIVATE KEY@example.com\n",
        )
        .unwrap();
        let work = dir();
        let pinned = Workspace::open_with_home(work.path(), Some(home.path())).unwrap();
        for root in [home.path().join(".ssh"), repo.path().join(".git")] {
            let found = run(
                Tool::Search,
                &json!({"pattern": "PRIVATE KEY", "path": root.to_str().unwrap()}),
                &pinned,
                true,
                &AtomicBool::new(false),
            )
            .unwrap();
            // It says what it withheld, so "no line" is never taken for "not there".
            assert!(
                found.starts_with("No line contains") && found.ends_with(&withheld(1)),
                "{root:?}: {found}"
            );
        }
    }

    #[test]
    fn a_search_wider_than_the_open_file_limit_misses_nothing() {
        let d = dir();
        // More sibling folders than a default soft limit of 1024 open files.
        for i in 0..2500 {
            std::fs::create_dir(d.path().join(format!("f{i:04}"))).unwrap();
        }
        std::fs::write(d.path().join("f2499/last.txt"), "needle\n").unwrap();
        let found = go(Tool::Search, &json!({"pattern": "needle"}), d.path()).unwrap();
        assert_eq!(found, "f2499/last.txt:1: needle");
    }

    #[test]
    fn the_folder_lists_the_same_every_time_and_through_a_link_inside() {
        let d = dir();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("sub/a.txt"), "").unwrap();
        std::os::unix::fs::symlink(d.path().join("sub"), d.path().join("alias")).unwrap();
        let pinned = ws(d.path());
        let list = |p: &str| {
            run(
                Tool::ListDir,
                &json!({"path": p}),
                &pinned,
                false,
                &AtomicBool::new(false),
            )
            .unwrap()
        };
        // The pinned folder's own handle is listed each time: never from where it last stopped.
        assert_eq!(list("."), "alias\nsub/");
        assert_eq!(list("."), "alias\nsub/");
        assert_eq!(list("alias"), "a.txt");
    }

    #[test]
    fn with_no_home_known_every_dot_path_and_every_search_asks() {
        let d = dir();
        std::fs::write(d.path().join("plain.txt"), "x").unwrap();
        let blind = Workspace::open_with_homes(d.path(), []).unwrap();
        let read = |p: &str| read_must_ask(&blind, Tool::ReadFile, &json!({"file_path": p}));
        assert!(!read("plain.txt"));
        assert!(read(".bashrc") && read(".config/app/token"));
        assert!(read_must_ask(
            &blind,
            Tool::Search,
            &json!({"pattern": "x"})
        ));
        // A home that does not resolve is not known either.
        let gone = Workspace::open_with_home(d.path(), Some(Path::new("/no/such/home"))).unwrap();
        assert!(read_must_ask(
            &gone,
            Tool::ReadFile,
            &json!({"file_path": ".ssh/id"})
        ));
        // The account's own home is found whatever `$HOME` says.
        assert!(account_home().is_some());
    }

    #[test]
    fn a_folder_that_holds_home_asks_for_its_dotfiles_and_a_search_of_it() {
        let home = dir();
        std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
        std::fs::create_dir_all(home.path().join("projects/app")).unwrap();
        // The thread's folder is home itself.
        let at_home = Workspace::open_with_home(home.path(), Some(home.path())).unwrap();
        let read =
            |w: &Workspace, p: &str| read_must_ask(w, Tool::ReadFile, &json!({"file_path": p}));
        assert!(read(&at_home, ".ssh/id_ed25519"));
        assert!(read(&at_home, ".bashrc"));
        assert!(!read(&at_home, "projects/app/main.rs"));
        let search = |w: &Workspace, p: &str| {
            read_must_ask(w, Tool::Search, &json!({"pattern": "x", "path": p}))
        };
        assert!(search(&at_home, "."), "a search of all of home");
        assert!(!search(&at_home, "projects"));
        assert!(read_must_ask(
            &at_home,
            Tool::ListDir,
            &json!({"path": ".ssh"})
        ));
        // Approved, a search of all of home still never reads its dotfiles.
        std::fs::write(home.path().join(".ssh/id_ed25519"), "PRIVATE KEY\n").unwrap();
        std::fs::write(home.path().join("projects/app/notes.md"), "PRIVATE KEY\n").unwrap();
        let found = run(
            Tool::Search,
            &json!({"pattern": "PRIVATE KEY"}),
            &at_home,
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            found,
            format!("projects/app/notes.md:1: PRIVATE KEY{}", withheld(1))
        );
        // The same from a folder outside it, approved to search home.
        let elsewhere = dir();
        let outside = Workspace::open_with_home(elsewhere.path(), Some(home.path())).unwrap();
        let found = run(
            Tool::Search,
            &json!({"pattern": "PRIVATE KEY", "path": home.path().to_str().unwrap()}),
            &outside,
            true,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            found,
            format!("projects/app/notes.md:1: PRIVATE KEY{}", withheld(1))
        );
        // A project below home is not exposed to home's dotfiles.
        let below = home.path().join("projects/app");
        let project = Workspace::open_with_home(&below, Some(home.path())).unwrap();
        std::fs::write(below.join(".prettierrc"), "{}").unwrap();
        assert!(!read(&project, ".prettierrc"));
        assert!(!search(&project, "."));
    }

    #[test]
    fn a_finished_command_ends_its_group_and_keeps_its_status() {
        let d = dir();
        let out = go(
            Tool::RunCommand,
            &json!({"command": "sleep 30 & echo $! > bg; echo hi; exit 4"}),
            d.path(),
        )
        .unwrap();
        assert!(out.contains("hi") && out.contains("(exit code 4)"), "{out}");
        let pid: libc::pid_t = std::fs::read_to_string(d.path().join("bg"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The job it left behind was ended with its group (only a zombie may remain). The kill
        // is delivered asynchronously, so give it a moment.
        let alive = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .unwrap_or_default()
                .rsplit(')')
                .next()
                .and_then(|rest| rest.split_whitespace().next())
                .is_some_and(|s| s != "Z" && s != "X")
        };
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while alive() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(), "the background job outlived its command");
    }

    #[test]
    fn edits_must_match_once_unless_all_are_asked_for() {
        let d = dir();
        let file = d.path().join("f.rs");
        std::fs::write(&file, "a b a").unwrap();
        let edit = |old: &str, new: &str, all: bool| {
            go(
                Tool::EditFile,
                &json!({"file_path": "f.rs", "old_string": old, "new_string": new, "replace_all": all}),
                d.path(),
            )
        };
        assert!(edit("a", "x", false).unwrap_err().contains("2 times"));
        assert!(edit("zz", "x", false).is_err());
        assert!(edit("", "x", false).is_err());
        edit("b", "c", false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a c a");
        edit("a", "x", true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x c x");
    }

    #[test]
    fn an_edit_of_a_file_that_is_not_utf8_changes_nothing() {
        let d = dir();
        let file = d.path().join("latin1.txt");
        let bytes = b"caf\xe9 old\n".to_vec();
        std::fs::write(&file, &bytes).unwrap();
        let err = go(
            Tool::EditFile,
            &json!({"file_path": "latin1.txt", "old_string": "old", "new_string": "new"}),
            d.path(),
        )
        .unwrap_err();
        assert!(err.contains("not UTF-8"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }

    #[test]
    fn writes_create_folders_and_lists_mark_them() {
        let d = dir();
        go(
            Tool::WriteFile,
            &json!({"file_path": "new/deep/f.txt", "content": "hi"}),
            d.path(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(d.path().join("new/deep/f.txt")).unwrap(),
            "hi"
        );
        assert_eq!(
            go(Tool::ListDir, &json!({"path": "."}), d.path()).unwrap(),
            "new/"
        );
    }

    #[test]
    fn search_finds_lines_and_skips_generated_trees_and_binaries() {
        let d = dir();
        std::fs::create_dir_all(d.path().join("src")).unwrap();
        std::fs::create_dir_all(d.path().join("target")).unwrap();
        std::fs::write(d.path().join("src/a.rs"), "fn needle() {}\nother\n").unwrap();
        std::fs::write(d.path().join("target/b.rs"), "needle\n").unwrap();
        std::fs::write(d.path().join("bin"), b"needle\0").unwrap();
        let out = go(Tool::Search, &json!({"pattern": "needle"}), d.path()).unwrap();
        assert_eq!(out, "src/a.rs:1: fn needle() {}");
        let none = go(Tool::Search, &json!({"pattern": "absent"}), d.path()).unwrap();
        assert!(none.starts_with("No line contains"));
    }

    #[test]
    fn a_file_too_large_to_search_is_counted_never_skipped_silently() {
        let d = dir();
        std::fs::write(d.path().join("a.rs"), "needle\n").unwrap();
        let mut big = "needle\n".to_owned();
        big.push_str(&"x".repeat(MAX_SEARCH_FILE as usize));
        std::fs::write(d.path().join("big.log"), big).unwrap();
        let out = go(Tool::Search, &json!({"pattern": "needle"}), d.path()).unwrap();
        assert!(out.starts_with("a.rs:1: needle"), "{out}");
        assert!(out.contains("1 folders or files could not be"), "{out}");
    }

    #[test]
    fn commands_run_in_the_folder_and_report_failure() {
        let d = dir();
        std::fs::write(d.path().join("marker"), "").unwrap();
        let out = go(Tool::RunCommand, &json!({"command": "ls"}), d.path()).unwrap();
        assert!(out.contains("marker"));
        let failed = go(
            Tool::RunCommand,
            &json!({"command": "echo oops >&2; exit 3"}),
            d.path(),
        )
        .unwrap();
        assert!(failed.contains("oops") && failed.contains("(exit code 3)"));
    }

    /// A read that may not ask reads only what a read would without asking: inside the folder,
    /// a link judged where it leads, and never a pipe, a sensitive or a hard-linked file.
    #[test]
    fn an_unasked_read_reads_only_what_may_be_read_without_asking() {
        let d = dir();
        let outside = dir();
        std::fs::write(d.path().join("chart.png"), b"inside").unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("sub/a.png"), b"nested").unwrap();
        std::fs::write(outside.path().join("secret.png"), b"outside").unwrap();
        let w = ws(d.path());
        let real = d.path().canonicalize().unwrap();

        let (at, bytes) = read_unasked(&w, "chart.png", 1024).unwrap();
        assert_eq!((at, bytes), (real.join("chart.png"), b"inside".to_vec()));
        let abs = d.path().join("sub/a.png");
        assert_eq!(
            read_unasked(&w, abs.to_str().unwrap(), 1024).unwrap().1,
            b"nested"
        );
        // A link inside the folder to a file inside it is read where it leads.
        std::os::unix::fs::symlink(d.path().join("sub/a.png"), d.path().join("in.png")).unwrap();
        assert_eq!(
            read_unasked(&w, "in.png", 1024).unwrap(),
            (real.join("sub/a.png"), b"nested".to_vec())
        );

        // Outside: asked for, so never read here; a link inside leading out is judged there.
        let out = outside.path().join("secret.png");
        let outside_real = outside.path().canonicalize().unwrap().join("secret.png");
        for path in [out.to_str().unwrap().to_owned(), "../x.png".to_owned()] {
            assert!(
                matches!(
                    read_unasked(&w, &path, 1024),
                    Err(UnaskedRead::MustAsk { outside: true, .. })
                ),
                "{path}"
            );
        }
        std::os::unix::fs::symlink(&out, d.path().join("link.png")).unwrap();
        assert_eq!(
            read_unasked(&w, "link.png", 1024),
            Err(UnaskedRead::MustAsk {
                target: outside_real,
                outside: true
            })
        );

        // Inside but asked for: a sensitive file, or one with a second hard link.
        std::fs::create_dir(d.path().join(".git")).unwrap();
        std::fs::write(d.path().join(".git/x.png"), b"git").unwrap();
        std::fs::hard_link(d.path().join("chart.png"), d.path().join("twin.png")).unwrap();
        for path in [".git/x.png", "twin.png"] {
            assert!(
                matches!(
                    read_unasked(&w, path, 1024),
                    Err(UnaskedRead::MustAsk { outside: false, .. })
                ),
                "{path}"
            );
        }

        // A pipe is refused at once, never waited on; a folder, a missing file and an
        // over-long one fail with a sentence naming them.
        let fifo = d.path().join("pipe");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path string; makes a FIFO in the test's own folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        match read_unasked(&w, "pipe", 1024) {
            Err(UnaskedRead::Failed(why)) => assert!(why.contains("not a regular file"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        for (path, said) in [
            ("sub", "is a folder"),
            ("missing.png", "Cannot read"),
            ("sub/a.png", "too large"),
        ] {
            match read_unasked(&w, path, 3) {
                Err(UnaskedRead::Failed(why)) => assert!(why.contains(said), "{path}: {why}"),
                other => panic!("{path}: {other:?}"),
            }
        }
    }
}
