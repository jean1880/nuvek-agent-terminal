use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

const BUBBLEWRAP: [&str; 4] = [
    "/usr/bin/bwrap",
    "/bin/bwrap",
    "/usr/local/bin/bwrap",
    "/run/current-system/sw/bin/bwrap",
];
const SYSTEM_LINKS: [&str; 6] = ["/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32"];
const SYSTEM_PATH: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];
const CREDENTIAL_FILES: [&str; 2] = ["credentials.toml", "credentials"];
const SECRET_IN_HOME: [&str; 24] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".password-store",
    ".mozilla",
    ".thunderbird",
    ".claude",
    ".codex",
    ".gemini",
    ".antigravity",
    ".agents",
    ".config/gh",
    ".config/gcloud",
    ".config/op",
    ".config/rclone",
    ".config/google-chrome",
    ".config/chromium",
    ".config/agent-terminal",
    ".local/state/agent-terminal",
    ".cache/agent-terminal",
    ".local/share/keyrings",
];
const SECRET_BY_VARIABLE: [(&str, &str); 7] = [
    ("CLAUDE_CONFIG_DIR", ""),
    ("CODEX_HOME", ""),
    ("GNUPGHOME", ""),
    ("XDG_RUNTIME_DIR", ""),
    ("XDG_CONFIG_HOME", "gh"),
    ("XDG_CONFIG_HOME", "agent-terminal"),
    ("XDG_STATE_HOME", "agent-terminal"),
];
const SYSTEM_PRIVATE: [&str; 6] = ["/run", "/var/run", "/proc", "/sys", "/dev", "/root"];
const SHARED_TEMPORARY: [&str; 2] = ["/tmp", "/var/tmp"];

/// What keeps the tests of a merged tree away from everything but that tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sandbox {
    Bubblewrap(PathBuf),
    #[cfg(test)]
    Open,
}

/// The folders a confined command sees beside the system's own.
#[derive(Debug, Clone, Copy)]
pub(super) struct View<'a> {
    pub tree: &'a Path,
    pub objects: &'a Path,
    pub readable: &'a [PathBuf],
    pub home: Option<&'a Path>,
}

impl Sandbox {
    /// Finds the system's bubblewrap.
    pub fn find() -> Result<Self, String> {
        BUBBLEWRAP
            .iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
            .map(Self::Bubblewrap)
            .ok_or_else(|| {
                "The merge queue runs tests only inside bubblewrap, which is not installed. \
                 Install the bubblewrap package, then start the queue again."
                    .to_owned()
            })
    }

    /// Builds the process that runs `command` with a shell inside `view`'s tree.
    pub(super) fn command(&self, view: &View<'_>, command: &str) -> Command {
        match self {
            Self::Bubblewrap(program) => {
                let mut cmd = Command::new(program);
                cmd.args(arguments(
                    view,
                    std::env::var_os("PATH").as_deref(),
                    command,
                ))
                .current_dir("/");
                cmd
            }
            #[cfg(test)]
            Self::Open => {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", command]).current_dir(view.tree);
                cmd
            }
        }
    }
}

/// Builds bubblewrap's arguments: no network, no host process, no environment, one writable folder.
fn arguments(view: &View<'_>, path: Option<&OsStr>, command: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut add = |parts: &[&OsStr]| args.extend(parts.iter().map(|p| (*p).to_owned()));
    let os = OsStr::new;
    for flag in [
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
    ] {
        add(&[os(flag)]);
    }
    add(&[os("--cap-drop"), os("ALL")]);
    for dir in ["/usr", "/etc"] {
        add(&[os("--ro-bind"), os(dir), os(dir)]);
    }
    for dir in SYSTEM_LINKS {
        match std::fs::read_link(dir) {
            Ok(target) => add(&[os("--symlink"), target.as_os_str(), os(dir)]),
            Err(_) => add(&[os("--ro-bind-try"), os(dir), os(dir)]),
        }
    }
    add(&[os("--proc"), os("/proc"), os("--dev"), os("/dev")]);
    for dir in ["/tmp", "/var/tmp", "/run"] {
        add(&[os("--tmpfs"), os(dir)]);
    }
    if let Some(home) = view.home {
        add(&[os("--tmpfs"), home.as_os_str()]);
    }
    for dir in view.readable {
        add(&[os("--ro-bind"), dir.as_os_str(), dir.as_os_str()]);
        for name in CREDENTIAL_FILES {
            let file = dir.join(name);
            if file.exists() {
                add(&[os("--ro-bind"), os("/dev/null"), file.as_os_str()]);
            }
        }
    }
    add(&[
        os("--ro-bind"),
        view.objects.as_os_str(),
        view.objects.as_os_str(),
    ]);
    add(&[os("--bind"), view.tree.as_os_str(), view.tree.as_os_str()]);
    add(&[os("--chdir"), view.tree.as_os_str()]);
    let search = search_path(path, view.readable);
    let home = view.home.map_or(os("/tmp"), Path::as_os_str);
    for (name, value) in [
        ("PATH", search.as_os_str()),
        ("HOME", home),
        ("TMPDIR", os("/tmp")),
        ("LANG", os("C.UTF-8")),
    ] {
        add(&[os("--setenv"), os(name), value]);
    }
    add(&[os("--"), os("/bin/sh"), os("-c"), os(command)]);
    args
}

/// Returns the app's own search path less the folders a confined command cannot see.
fn search_path(path: Option<&OsStr>, readable: &[PathBuf]) -> OsString {
    let mut dirs: Vec<PathBuf> = path
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
    dirs.retain(|dir| dir.starts_with("/usr") || readable.iter().any(|r| dir.starts_with(r)));
    for dir in SYSTEM_PATH.map(PathBuf::from) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| OsString::from(SYSTEM_PATH.join(":")))
}

/// Returns the folders that hold credentials, agents' settings or sockets, whether or not they exist.
pub(super) fn secret_folders(
    home: Option<&Path>,
    var: &dyn Fn(&str) -> Option<PathBuf>,
) -> Vec<PathBuf> {
    let in_home = home
        .into_iter()
        .flat_map(|home| SECRET_IN_HOME.map(|name| home.join(name)));
    let named = SECRET_BY_VARIABLE
        .iter()
        .filter_map(|(name, below)| Some(var(name)?.join(below)))
        .filter(|dir| dir.is_absolute());
    SYSTEM_PRIVATE
        .map(PathBuf::from)
        .into_iter()
        .chain(in_home)
        .chain(named)
        .collect()
}

/// Returns whether a folder directly holds a socket, which a read-only view still lets tests use.
fn holds_socket(dir: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::FileTypeExt;
    for entry in std::fs::read_dir(dir)? {
        if entry?.file_type()?.is_socket() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuses a folder to be read by tests that would show them the home folder, the repository, a secret or a socket.
pub(super) fn check_readable(
    dir: &Path,
    home: Option<&Path>,
    repo: &Path,
    secrets: &[PathBuf],
) -> Result<(), String> {
    let refused = |why: &str| {
        Err(format!(
            "{} cannot be shown to the tests: {why}",
            dir.display()
        ))
    };
    if !dir.is_absolute() {
        return refused("its path is not absolute");
    }
    let real = match dir.canonicalize() {
        Ok(real) if real.is_dir() => real,
        Ok(_) => return refused("it is not a folder"),
        Err(e) => return refused(&e.to_string()),
    };
    if real != dir {
        return refused("its path goes through a link");
    }
    let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if home.is_some_and(|home| resolved(home).starts_with(&real)) {
        return refused("it holds your home folder");
    }
    let repo = resolved(repo);
    if repo.starts_with(&real) || real.starts_with(&repo) {
        return refused("it overlaps the repository");
    }
    for secret in secrets {
        for secret in [secret, &resolved(secret)] {
            if real.starts_with(secret) || secret.starts_with(&real) {
                return refused(&format!("it shows {}", secret.display()));
            }
        }
    }
    if crate::git::is_secret_path(&real) || crate::git::is_secret_path(&real.join("file")) {
        return refused("its name is one that holds credentials");
    }
    if SHARED_TEMPORARY.iter().any(|tmp| real == Path::new(tmp)) {
        return refused("every program keeps its temporary files there");
    }
    match holds_socket(&real) {
        Ok(false) => Ok(()),
        Ok(true) => refused("it holds a socket of a running program"),
        Err(e) => refused(&e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sandbox_is_closed_by_its_arguments() {
        let readable = [PathBuf::from("/opt/tools")];
        let view = View {
            tree: Path::new("/home/u/scratch/tree"),
            objects: Path::new("/home/u/repo/.git/objects"),
            readable: &readable,
            home: Some(Path::new("/home/u")),
        };
        let args: Vec<String> = arguments(
            &view,
            Some(OsStr::new("/home/u/bin:/opt/tools/bin:/usr/bin:relative")),
            "make test; echo --bind",
        )
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect();
        for flag in [
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
        ] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        assert!(!args.iter().any(|a| a == "--share-net"));
        let writable: Vec<&[String]> = args
            .windows(3)
            .filter(|w| w[0].starts_with("--bind") || w[0].starts_with("--dev-bind"))
            .collect();
        assert_eq!(writable.len(), 1, "one writable folder: {writable:?}");
        assert_eq!(writable[0][1], "/home/u/scratch/tree");
        let at = |pair: [&str; 2]| args.windows(2).position(|w| w == pair).unwrap();
        assert!(at(["--tmpfs", "/home/u"]) < at(["--bind", "/home/u/scratch/tree"]));
        let path = args.iter().position(|a| a == "PATH").unwrap();
        assert_eq!(
            args[path + 1],
            "/opt/tools/bin:/usr/bin:/usr/local/bin:/bin"
        );
        assert_eq!(
            &args[args.len() - 4..],
            ["--", "/bin/sh", "-c", "make test; echo --bind"]
        );
    }

    #[test]
    fn a_folder_that_would_show_a_secret_or_a_socket_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (home, repo, elsewhere) = (root.join("home"), root.join("repo"), root.join("keys"));
        let codex = root.join("agents/codex");
        for dir in [
            &repo,
            &elsewhere,
            &codex,
            &home.join(".config/gh"),
            &home.join(".config/tool"),
            &home.join(".claude/projects"),
            &home.join(".cargo/bin"),
            &home.join("work/.aws"),
            &home.join("open"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&elsewhere, home.join(".ssh")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(home.join("open/s")).unwrap();
        let secrets = secret_folders(Some(&home), &|name| {
            (name == "CODEX_HOME").then(|| codex.clone())
        });
        let check = |dir: &Path| check_readable(dir, Some(&home), &repo, &secrets);
        for fine in [".cargo", ".cargo/bin", ".config/tool"] {
            assert_eq!(check(&home.join(fine)), Ok(()), "{fine}");
        }
        for refused in [
            home.clone(),
            home.join(".ssh"),
            elsewhere,
            home.join(".config"),
            home.join(".config/gh"),
            home.join(".claude"),
            home.join(".claude/projects"),
            home.join("work/.aws"),
            home.join("open"),
            codex.clone(),
            root.join("agents"),
            "/run".into(),
            "/var".into(),
            "/var/run".into(),
            "/tmp".into(),
            "/dev/shm".into(),
        ] {
            assert!(check(&refused).is_err(), "{}", refused.display());
        }
        for name in [".ssh", ".gnupg", ".aws", ".config/gh", ".codex", ".gemini"] {
            assert!(secrets.contains(&home.join(name)), "{name}");
        }
    }

    #[test]
    fn a_folder_that_would_show_the_home_or_the_repository_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (home, repo, tools) = (
            root.join("home"),
            root.join("home/repo"),
            root.join("tools"),
        );
        for dir in [&repo.join(".git"), &tools] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let link = root.join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        let check = |dir: &Path| check_readable(dir, Some(&home), &repo, &[]);
        assert_eq!(check(&tools), Ok(()));
        for refused in [
            Path::new("/"),
            &root,
            &home,
            &repo,
            &repo.join(".git"),
            &link,
            &root.join("gone"),
            Path::new("tools"),
        ] {
            assert!(check(refused).is_err(), "{}", refused.display());
        }
    }
}
