use std::ffi::OsString;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use agent_core::agent_lock::{
    bound_sockets, claude_project_name, mounts, Mount, Pinned, Plan, Step, HELPER_PATH,
    PRIVATE_FOLDERS, PRIVATE_FOLDERS_ALWAYS, READY,
};
use agent_core::sensitive::{names_credentials, CREDENTIAL_PATHS};

mod helper;
mod repository;

pub use helper::main;

const BWRAP_PLACES: [&str; 3] = [
    "/usr/bin/bwrap",
    "/usr/local/bin/bwrap",
    "/run/current-system/sw/bin/bwrap",
];
const SYSTEM_SHOWN: [&str; 5] = [
    "/usr",
    "/etc",
    "/sys/devices",
    "/sys/class",
    "/sys/fs/cgroup",
];
const SYSTEM_LINKS: [&str; 6] = ["/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32"];
const SYSTEM_LAYERED: [&str; 6] = ["/opt", "/srv", "/var", "/nix", "/mnt", "/media"];
const NEVER_A_PROJECT: [&str; 7] = ["/proc", "/sys", "/dev", "/run", "/etc", "/usr", "/boot"];
const DISKS: [&str; 6] = ["btrfs", "ext4", "xfs", "f2fs", "zfs", "bcachefs"];
const MOST_STEPS: usize = 4_000;
const CHECK_SECS: u64 = 20;

/// What a locked Claude process needs beyond the system and its project.
pub struct Request<'a> {
    pub folder: &'a Path,
    pub home: &'a Path,
    pub config: &'a Path,
    pub state_file: &'a Path,
    pub helper: &'a Path,
    pub sign_in_copy: Option<&'a Path>,
    pub state_copy: Option<&'a Path>,
}

/// Returns a path as text, or why it cannot be used.
fn text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not valid UTF-8", path.display()))
}

/// Returns a path with every link followed.
fn real(path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path).map_err(|e| format!("{} could not be read: {e}", path.display()))
}

/// Returns a writable folder's identity, refusing anything but a real folder.
fn pin(path: &Path) -> Result<Pinned, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("{} could not be read: {e}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a folder", path.display()));
    }
    Ok(Pinned {
        path: text(path)?,
        device: meta.dev(),
        inode: meta.ino(),
    })
}

/// Opens a folder for writing in `plan` and records its identity.
fn open(plan: &mut Plan, path: &Path) -> Result<(), String> {
    let pinned = pin(path)?;
    plan.steps.push(Step::Open(pinned.path.clone()));
    plan.writable.push(pinned);
    Ok(())
}

/// Returns the project folder, refusing one the lock could not contain.
fn project(request: &Request, home: &Path) -> Result<PathBuf, String> {
    let given = request.folder;
    let folder = real(given)?;
    let below_home = given
        .strip_prefix(request.home)
        .or_else(|_| given.strip_prefix(home));
    let plain = match below_home {
        Ok(rest) => home.join(rest) == folder,
        Err(_) => folder == given,
    };
    if !plain {
        return Err(format!(
            "{} is reached through a link; open {} instead",
            given.display(),
            folder.display()
        ));
    }
    if home.starts_with(&folder) {
        return Err("the folder is your home folder, or holds it".to_owned());
    }
    if NEVER_A_PROJECT.iter().any(|p| folder.starts_with(p))
        || ["/tmp", "/var/tmp"].iter().any(|p| folder == Path::new(p))
    {
        return Err(format!("{} belongs to the system", folder.display()));
    }
    if let Some(hidden) = CREDENTIAL_PATHS
        .iter()
        .find(|p| folder.starts_with(home.join(p)))
    {
        return Err(format!(
            "the folder is inside ~/{hidden}, which the lock hides"
        ));
    }
    Ok(folder)
}

/// Adds the steps that show a folder with its sockets dead and its disks included.
fn view(path: &Path, mounted: &[Mount], steps: &mut Vec<Step>) -> Result<(), String> {
    if steps.len() > MOST_STEPS {
        return Err("there are too many folders and drives to show in the lock".to_owned());
    }
    let Some(at) = path.to_str() else {
        return Ok(());
    };
    let below =
        |mount: &&Mount| Path::new(&mount.at) != path && Path::new(&mount.at).starts_with(path);
    if !mounted.iter().any(|m| below(&m)) {
        steps.push(Step::Layer(at.to_owned()));
        return Ok(());
    }
    steps.push(Step::Folder(at.to_owned()));
    let Ok(entries) = std::fs::read_dir(path) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let (path, Ok(kind)) = (entry.path(), entry.file_type()) else {
            continue;
        };
        let Some(at) = path.to_str() else {
            continue;
        };
        if kind.is_symlink() {
            if let Some(to) = std::fs::read_link(&path)
                .ok()
                .and_then(|to| to.to_str().map(str::to_owned))
            {
                steps.push(Step::Link {
                    to,
                    at: at.to_owned(),
                });
            }
        } else if kind.is_file() {
            steps.push(Step::show(at));
        } else if kind.is_dir() {
            let drive = mounted.iter().find(|m| m.at == at);
            let shown = drive.is_none_or(|m| DISKS.contains(&m.kind.as_str()));
            if shown && std::fs::read_dir(&path).is_ok() {
                view(&path, mounted, steps)?;
            }
        }
    }
    Ok(())
}

/// Adds the system's folders.
fn show_system(mounted: &[Mount], steps: &mut Vec<Step>) -> Result<(), String> {
    for path in SYSTEM_SHOWN {
        steps.push(Step::show(path));
    }
    for path in SYSTEM_LINKS {
        match std::fs::read_link(path) {
            Ok(to) => steps.push(Step::Link {
                to: text(&to)?,
                at: path.to_owned(),
            }),
            Err(_) if Path::new(path).is_dir() => steps.push(Step::show(path)),
            Err(_) => {}
        }
    }
    for path in SYSTEM_LAYERED {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            view(Path::new(path), mounted, steps)?;
        }
    }
    steps.push(Step::Folder("/run".to_owned()));
    steps.push(Step::Scratch("/tmp".to_owned()));
    steps.push(Step::Scratch("/var/tmp".to_owned()));
    if let Some(names) = std::fs::canonicalize("/etc/resolv.conf")
        .ok()
        .filter(|p| p.starts_with("/run"))
    {
        steps.push(Step::show(text(&names)?));
    }
    Ok(())
}

/// Adds the package caches, whose changes stay in memory.
fn keep_caches_private(
    home: &Path,
    mounted: &[Mount],
    steps: &mut Vec<Step>,
) -> Result<(), String> {
    for (i, name) in PRIVATE_FOLDERS.iter().enumerate() {
        let path = home.join(name);
        let divided = mounted.iter().any(|m| Path::new(&m.at).starts_with(&path));
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && !divided => steps.push(Step::Private(text(&path)?)),
            Err(_) if i < PRIVATE_FOLDERS_ALWAYS => steps.push(Step::Scratch(text(&path)?)),
            _ => {}
        }
    }
    Ok(())
}

/// Opens the one folder Claude keeps this project's sessions in.
fn open_sessions(plan: &mut Plan, config: &Path, folder: &Path) -> Result<(), String> {
    let name = claude_project_name(&text(folder)?)
        .ok_or("the folder's path is too long for Claude's own session folder")?;
    let sessions = config.join("projects").join(name);
    let memory = sessions.join("memory");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&memory)
        .map_err(|e| format!("{} could not be made: {e}", memory.display()))?;
    if real(&sessions)? != sessions {
        return Err(format!("{} is reached through a link", sessions.display()));
    }
    open(plan, &sessions)?;
    if std::fs::symlink_metadata(&memory).is_ok_and(|m| m.is_dir()) {
        plan.steps.push(Step::show(text(&memory)?));
    }
    Ok(())
}

/// Adds the steps that hide what holds credentials, and every socket in a writable folder.
fn hide(plan: &mut Plan, home: &Path, config: &Path, state_file: &Path) -> Result<(), String> {
    let mut hidden: Vec<PathBuf> = CREDENTIAL_PATHS.iter().map(|p| home.join(p)).collect();
    hidden.retain(|p| !config.starts_with(p) && p != state_file);
    let entries = std::fs::read_dir(home).map_err(|e| format!("your home folder: {e}"))?;
    for entry in entries.flatten() {
        let named = entry.file_name().to_str().is_some_and(|name| {
            names_credentials(name) || crate::git::is_secret_path(Path::new(name))
        });
        let file = entry.file_type().is_ok_and(|kind| !kind.is_dir());
        if named && file && !hidden.contains(&entry.path()) {
            hidden.push(entry.path());
        }
    }
    let table = std::fs::read_to_string("/proc/net/unix").unwrap_or_default();
    hidden.extend(
        bound_sockets(&table)
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| plan.writable.iter().any(|w| p.starts_with(&w.path)))
            .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_socket())),
    );
    for path in hidden {
        let Ok(path) = std::fs::canonicalize(path) else {
            continue;
        };
        if path.starts_with("/dev")
            || config.starts_with(&path)
            || plan.writable.iter().any(|w| Path::new(&w.path) == path)
        {
            continue;
        }
        let at = text(&path)?;
        plan.steps.push(if path.is_dir() {
            Step::HideFolder(at)
        } else {
            Step::HideFile(at)
        });
    }
    Ok(())
}

/// Works out everything a locked start of Claude is built from, or why it cannot be locked.
pub fn prepare(request: &Request) -> Result<Plan, String> {
    let bwrap = BWRAP_PLACES
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .ok_or("bubblewrap (bwrap) is not installed")?;
    let home = real(request.home)?;
    let folder = project(request, &home)?;
    let config = real(request.config)?;
    if folder.starts_with(&config) || config.starts_with(&folder) {
        return Err("the folder is Claude's own configuration folder, or holds it".to_owned());
    }
    let table = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|e| format!("the mounted drives could not be read: {e}"))?;
    let mounted = mounts(&table);
    let mut plan = Plan {
        bwrap: bwrap.to_owned(),
        folder: text(&folder)?,
        steps: Vec::new(),
        writable: Vec::new(),
    };
    show_system(&mounted, &mut plan.steps)?;
    plan.steps.push(Step::Show {
        from: text(request.helper)?,
        at: HELPER_PATH.to_owned(),
    });
    view(&home, &mounted, &mut plan.steps)?;
    keep_caches_private(&home, &mounted, &mut plan.steps)?;
    plan.steps.push(Step::Private(text(&config)?));
    open(&mut plan, &folder)?;
    repository::open(&mut plan, &folder, &home)?;
    open_sessions(&mut plan, &config, &folder)?;
    hide(&mut plan, &home, &config, request.state_file)?;
    if let Some(copy) = request.sign_in_copy {
        plan.steps.push(Step::Show {
            from: text(copy)?,
            at: text(&config.join(SIGN_IN_FILE))?,
        });
    }
    if let Some(copy) = request.state_copy {
        plan.steps.push(Step::Place {
            from: text(copy)?,
            at: text(&real(request.state_file)?)?,
        });
    }
    Ok(plan)
}

pub const SIGN_IN_FILE: &str = ".credentials.json";

/// Starts the lock once without the agent and returns why it does not hold, if it does not.
pub fn check(plan: &Plan, command: &[String], env: &[(OsString, OsString)]) -> Result<(), String> {
    let argv = plan.argv(command, true);
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)));
    let out = crate::exec::run_command_in_group(cmd, "bubblewrap", CHECK_SECS)?;
    if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == READY {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(said
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(
            || format!("bubblewrap ended with {}", out.status),
            |line| agent_core::redact::redact(line).chars().take(300).collect(),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home folder with a project in it.
    struct Home {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        folder: PathBuf,
    }

    fn home() -> Home {
        let tmp = tempfile::tempdir().expect("tmp");
        let home = std::fs::canonicalize(tmp.path()).expect("real").join("u");
        let folder = home.join("git/app");
        for dir in [".claude", ".ssh", ".config/gh", "git/app"] {
            std::fs::create_dir_all(home.join(dir)).expect("dir");
        }
        for file in [".claude.json", ".work_env", ".netrc", "notes.md"] {
            std::fs::write(home.join(file), "x").expect("file");
        }
        Home {
            _tmp: tmp,
            home,
            folder,
        }
    }

    fn plan_for(home: &Home, folder: &Path) -> Result<Plan, String> {
        prepare(&Request {
            folder,
            home: &home.home,
            config: &home.home.join(".claude"),
            state_file: &home.home.join(".claude.json"),
            helper: Path::new("/usr/bin/true"),
            sign_in_copy: None,
            state_copy: None,
        })
    }

    fn installed() -> bool {
        BWRAP_PLACES.iter().any(|p| Path::new(p).is_file())
    }

    #[test]
    fn only_the_project_and_its_sessions_are_opened_and_credentials_are_hidden() {
        if !installed() {
            return;
        }
        let home = home();
        let plan = plan_for(&home, &home.folder).expect("plan");
        let opened: Vec<_> = plan.writable.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(opened.len(), 2, "{opened:?}");
        assert_eq!(opened[0], home.folder.to_str().expect("utf-8"));
        assert!(opened[1].starts_with(home.home.join(".claude/projects").to_str().expect("utf-8")));
        let hides = |name: &str| {
            let at = home.home.join(name).to_str().expect("utf-8").to_owned();
            plan.steps.contains(&Step::HideFolder(at.clone()))
                || plan.steps.contains(&Step::HideFile(at))
        };
        for name in [".ssh", ".config/gh", ".work_env", ".netrc"] {
            assert!(hides(name), "{name}");
        }
        for name in [".claude", ".claude.json", "notes.md"] {
            assert!(!hides(name), "{name}");
        }
    }

    #[test]
    fn a_folder_the_lock_could_not_contain_is_refused() {
        if !installed() {
            return;
        }
        let home = home();
        let link = home.home.join("git/link");
        std::os::unix::fs::symlink(home.home.join(".config"), &link).expect("link");
        for folder in [
            home.home.clone(),
            home.home.parent().expect("parent").to_owned(),
            home.home.join(".config/gh"),
            home.home.join(".claude"),
            link,
            PathBuf::from("/"),
            PathBuf::from("/etc"),
            PathBuf::from("/tmp"),
        ] {
            assert!(plan_for(&home, &folder).is_err(), "{}", folder.display());
        }
    }

    #[test]
    fn a_folder_holding_a_drive_is_shown_entry_by_entry() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        for dir in ["disk", "share", "plain"] {
            std::fs::create_dir(root.join(dir)).expect("dir");
        }
        std::fs::write(root.join("file"), "x").expect("file");
        std::os::unix::fs::symlink("plain", root.join("link")).expect("link");
        let at = |name: &str| root.join(name).to_str().expect("utf-8").to_owned();
        let mounted = [("disk", "ext4"), ("share", "cifs")].map(|(name, kind)| Mount {
            at: at(name),
            writable: true,
            kind: kind.to_owned(),
        });
        let mut steps = Vec::new();
        view(&root, &mounted, &mut steps).expect("view");
        assert_eq!(steps[0], Step::Folder(text(&root).expect("text")));
        for wanted in [
            Step::Layer(at("disk")),
            Step::Layer(at("plain")),
            Step::show(at("file")),
            Step::Link {
                to: "plain".to_owned(),
                at: at("link"),
            },
        ] {
            assert!(steps.contains(&wanted), "{wanted:?} in {steps:?}");
        }
        assert_eq!(steps.len(), 5, "the network share is left out: {steps:?}");
    }
}
