use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::filediff::is_object_id;
use crate::git::{git_output_with_app, QUERY_TIMEOUT_SECS};
use crate::merge::config_env;

const LINK_FILE_CAP: u64 = 4096;
const MOST_ASKED: usize = 200;
const NO_HEAD: &str = "ref: refs/heads/none\n";

const PLAIN_SETTINGS: &[&str] = &[
    "core.attributesfile",
    "core.autocrlf",
    "core.checkstat",
    "core.eol",
    "core.excludesfile",
    "core.filemode",
    "core.ignorecase",
    "core.precomposeunicode",
    "core.symlinks",
    "core.trustctime",
];

type Settings = Vec<(String, String)>;

/// A git folder of the app's own over a repository's refs and objects, removed when dropped.
struct View(PathBuf);

impl View {
    fn of(git_dir: &Path) -> std::io::Result<Self> {
        let view = Self(crate::own_folder::create("report")?);
        let dir = &view.0;
        std::fs::create_dir(dir.join("objects"))?;
        std::fs::create_dir(dir.join("info"))?;
        for shared in [
            "refs",
            "packed-refs",
            "shallow",
            "info/exclude",
            "info/attributes",
        ] {
            symlink(git_dir.join(shared), dir.join(shared))?;
        }
        std::fs::write(dir.join("HEAD"), NO_HEAD)?;
        view.configure("sha1")?;
        Ok(view)
    }

    /// Writes the view's settings, which name no program.
    fn configure(&self, object_format: &str) -> std::io::Result<()> {
        let text = format!(
            "[core]\n\trepositoryformatversion = 1\n\tbare = false\n\thooksPath = /dev/null\n\
             \tfsmonitor = false\n\tuntrackedCache = false\n[protocol]\n\tallow = never\n\
             [extensions]\n\tobjectFormat = {object_format}\n"
        );
        std::fs::write(self.0.join("config"), text)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A repository asked without git taking any of its settings that could start a program.
pub(super) struct Reader {
    git_dir: PathBuf,
    view: View,
    settings: Settings,
    until: Instant,
}

/// Reads a small regular file of git's own, never through a link.
fn read_small(path: &Path) -> Option<OsString> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > LINK_FILE_CAP {
        return None;
    }
    let mut held = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(LINK_FILE_CAP).read_to_end(&mut held).ok()?;
    while held.last().is_some_and(|b| b"\r\n".contains(b)) {
        held.pop();
    }
    Some(OsString::from_vec(held))
}

/// Returns the folder a linked worktree's `.git` file names.
fn named_by(file: &Path) -> Option<PathBuf> {
    let held = read_small(file)?;
    let named = held.as_bytes().strip_prefix(b"gitdir: ")?;
    let at = file.parent()?.join(OsStr::from_bytes(named));
    at.canonicalize().ok()
}

/// Returns whether git's folder for a linked worktree says it is the one at `worktree`.
fn leads_back(admin: &Path, worktree: &Path) -> bool {
    let back = read_small(&admin.join("gitdir")).map(|at| admin.join(at));
    let top = back.as_deref().and_then(Path::parent);
    top.and_then(|top| top.canonicalize().ok())
        .is_some_and(|top| worktree.canonicalize().is_ok_and(|real| real == top))
}

/// Finds the shared git folder of the repository `dir` is in, from files alone.
fn git_dir_of(dir: &Path) -> Option<PathBuf> {
    let dir = dir.canonicalize().ok()?;
    let (top, meta) = dir.ancestors().find_map(|top| {
        let meta = std::fs::symlink_metadata(top.join(".git")).ok()?;
        Some((top, meta))
    })?;
    let git = top.join(".git");
    if meta.is_dir() {
        return Some(git);
    }
    let admin = named_by(&git)?;
    let worktrees = admin.parent().filter(|at| at.ends_with("worktrees"))?;
    leads_back(&admin, top).then(|| worktrees.parent().map(Path::to_path_buf))?
}

/// Splits what `git config --list -z` prints.
fn pairs(listed: &[u8]) -> Settings {
    String::from_utf8_lossy(listed)
        .split_terminator('\0')
        .map(|entry| entry.split_once('\n').unwrap_or((entry, "true")))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// Returns whether a folder that is a repository of its own has files in it.
fn is_filled(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut held| held.next().is_some())
}

impl Reader {
    /// Opens the repository `dir` is in, unless it is kept in a way that cannot be read here.
    pub fn open(dir: &Path, until: Instant, user_settings: Option<&Path>) -> Option<Self> {
        let git_dir = git_dir_of(dir)?;
        if !git_dir.join("refs").is_dir() || git_dir.join("reftable").exists() {
            return None;
        }
        let mut reader = Self {
            view: View::of(&git_dir).ok()?,
            git_dir,
            settings: Vec::new(),
            until,
        };
        let file = reader.git_dir.join("config");
        let listed = ["config", "--file", file.to_str()?, "--includes"];
        let view = reader.view.0.clone();
        let real = reader.git_dir.clone();
        let real = [("GIT_DIR", real.as_os_str())];
        let own = [&listed[..], &["--list", "-z"]].concat();
        let own = pairs(&reader.ask(&view, &own, &real)?);
        let users = ["config", "--includes", "--list", "-z"];
        let mut env = real.to_vec();
        env.extend(user_settings.map(|file| ("GIT_CONFIG_GLOBAL", file.as_os_str())));
        let users = reader.run(&view, &users, &env, false);
        let named = |key: &str| own.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v);
        if named("extensions.refstorage").is_some_and(|kind| kind != "files") {
            return None;
        }
        match named("extensions.objectformat").map(String::as_str) {
            None | Some("sha1") => {}
            Some("sha256") => reader.view.configure("sha256").ok()?,
            Some(_) => return None,
        }
        reader.settings = pairs(&users?)
            .into_iter()
            .chain(own)
            .filter(|(key, _)| PLAIN_SETTINGS.contains(&key.as_str()))
            .collect();
        Some(reader)
    }

    /// Runs git in `dir` on the view, with the user's own settings only when they are asked for.
    fn run(
        &self,
        dir: &Path,
        args: &[&str],
        more: &[(&str, &OsStr)],
        only_ours: bool,
    ) -> Option<Vec<u8>> {
        let left = self.until.checked_duration_since(Instant::now())?;
        let objects = self.git_dir.join("objects");
        let config = config_env(&self.settings);
        let mut env: Vec<(&str, &OsStr)> = config
            .iter()
            .map(|(name, value)| (name.as_str(), OsStr::new(value)))
            .collect();
        env.extend([
            ("GIT_DIR", self.view.0.as_os_str()),
            ("GIT_OBJECT_DIRECTORY", objects.as_os_str()),
            ("GIT_NO_LAZY_FETCH", OsStr::new("1")),
            ("GIT_NO_REPLACE_OBJECTS", OsStr::new("1")),
        ]);
        if only_ours {
            env.extend([
                ("GIT_CONFIG_GLOBAL", OsStr::new("/dev/null")),
                ("GIT_CONFIG_NOSYSTEM", OsStr::new("1")),
            ]);
        }
        env.extend(more);
        let secs = left.as_secs().clamp(1, QUERY_TIMEOUT_SECS);
        let out = git_output_with_app(dir, args, &env, secs).ok()?;
        out.status.success().then_some(out.stdout)
    }

    fn ask(&self, dir: &Path, args: &[&str], more: &[(&str, &OsStr)]) -> Option<Vec<u8>> {
        self.run(dir, args, more, true)
    }

    /// Returns the commits the local branches are at.
    pub fn tips(&self) -> Option<HashMap<String, String>> {
        let format = "--format=%(refname:lstrip=2) %(objectname)";
        let out = self.ask(&self.view.0, &["for-each-ref", format, "refs/heads"], &[])?;
        let text = String::from_utf8_lossy(&out);
        let pairs = text.lines().filter_map(|line| line.rsplit_once(' '));
        Some(pairs.map(|(name, tip)| (name.into(), tip.into())).collect())
    }

    /// Returns whether `tip` has a commit that `base` has not.
    pub fn is_ahead(&self, base: &str, tip: &str) -> Option<bool> {
        if base.starts_with('-') {
            return None;
        }
        let range = format!("{base}..{tip}");
        let args = ["rev-list", "-n", "1", range.as_str(), "--"];
        Some(!self.ask(&self.view.0, &args, &[])?.is_empty())
    }

    /// Finds git's folder for a linked worktree, if the worktree's own `.git` still names it.
    fn admin_of(&self, worktree: &Path) -> Option<PathBuf> {
        let admin = named_by(&worktree.join(".git"))?;
        let ours = self.git_dir.join("worktrees").canonicalize().ok()?;
        (admin.parent() == Some(ours.as_path()) && leads_back(&admin, worktree)).then_some(admin)
    }

    /// Returns whether a linked worktree has something other than `branch` checked out.
    pub fn is_elsewhere(&self, worktree: &Path, branch: &str) -> bool {
        let head = self
            .admin_of(worktree)
            .and_then(|admin| read_small(&admin.join("HEAD")));
        head.is_some_and(|head| head != *format!("ref: refs/heads/{branch}"))
    }

    /// Returns whether a worktree holds changes or new files that no commit does, if that is certain.
    pub fn has_uncommitted(&self, worktree: &Path) -> Option<bool> {
        let admin = self.admin_of(worktree)?;
        let index = admin.join("index");
        if !std::fs::symlink_metadata(&index).is_ok_and(|m| m.is_file()) {
            return None;
        }
        let head = read_small(&admin.join("HEAD"))?;
        let head = head.to_str()?;
        if !is_object_id(head) && !head.starts_with("ref: refs/heads/") {
            return None;
        }
        let ours = self.view.0.join("HEAD");
        std::fs::write(&ours, format!("{head}\n")).ok()?;
        let found = self.changes(worktree, &index);
        std::fs::write(&ours, NO_HEAD).ok()?;
        found
    }

    fn changes(&self, worktree: &Path, index: &Path) -> Option<bool> {
        let env = [
            ("GIT_WORK_TREE", worktree.as_os_str()),
            ("GIT_INDEX_FILE", index.as_os_str()),
        ];
        let status = [
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=normal",
            "--ignore-submodules=all",
        ];
        let status = self.ask(worktree, &status, &env)?;
        let mut edited = Vec::new();
        for entry in status.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
            match entry.strip_prefix(b" M ") {
                Some(path) => edited.push(path),
                None => return Some(true),
            }
        }
        if !edited.is_empty() {
            return self
                .any_unfiltered(worktree, &edited, &env)?
                .then_some(true);
        }
        let listed = self.ask(worktree, &["ls-files", "-s", "-z"], &env)?;
        let holds_other = listed
            .split(|b| *b == 0)
            .filter(|entry| entry.starts_with(b"160000 "))
            .filter_map(|entry| entry.splitn(2, |b| *b == b'\t').nth(1))
            .any(|path| is_filled(&worktree.join(OsStr::from_bytes(path))));
        (!holds_other).then_some(false)
    }

    /// Returns whether one of `paths` has no filter, so that git compared what is really in it.
    fn any_unfiltered(
        &self,
        worktree: &Path,
        paths: &[&[u8]],
        env: &[(&str, &OsStr)],
    ) -> Option<bool> {
        let named = paths
            .iter()
            .filter_map(|path| std::str::from_utf8(path).ok());
        let mut args = vec!["check-attr", "-z", "filter", "--"];
        args.extend(named.take(MOST_ASKED));
        let told = self.ask(worktree, &args, env)?;
        let mut values = told.split(|b| *b == 0).skip(2).step_by(3);
        Some(values.any(|value| matches!(value, b"unspecified" | b"unset")))
    }
}
