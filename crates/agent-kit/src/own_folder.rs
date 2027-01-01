use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::provider_key::private_root;

const DIR: &str = "git";
const NAME_TRIES: u32 = 100;

/// Returns the folders the app's own git folders may go under, best first.
fn bases(runtime: Option<&str>, data: Option<&str>, home: Option<&str>) -> Vec<PathBuf> {
    let absolute = |dir: Option<&str>| dir.map(PathBuf::from).filter(|dir| dir.is_absolute());
    let data = absolute(data).or_else(|| Some(absolute(home)?.join(".local/share")));
    [absolute(runtime), data].into_iter().flatten().collect()
}

/// Returns whether `base`, with links followed, lies in one of the `shared` folders.
fn is_shared(base: &Path, shared: &[PathBuf]) -> std::io::Result<bool> {
    let base = std::fs::canonicalize(base)?;
    Ok(shared
        .iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .any(|dir| base.starts_with(dir)))
}

/// Creates a new empty folder in the app's private folder under `base`, unless that is in a `shared` one.
fn create_in(base: &Path, shared: &[PathBuf], label: &str) -> std::io::Result<PathBuf> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(base)?;
    if is_shared(base, shared)? {
        return Err(std::io::Error::other(format!(
            "{} is in a shared temporary folder",
            base.display()
        )));
    }
    let root = base.join("agent-terminal").join(DIR);
    private_root(&root)?;
    let mut tries = 0;
    loop {
        let n = MADE.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!("{label}-{}-{n}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && tries < NAME_TRIES => tries += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Creates a new empty folder of the app's own, never in a shared temporary folder.
pub(crate) fn create(label: &str) -> std::io::Result<PathBuf> {
    let var = |name: &str| std::env::var(name).ok();
    let (runtime, data, home) = (var("XDG_RUNTIME_DIR"), var("XDG_DATA_HOME"), var("HOME"));
    let shared = ["/tmp".into(), "/var/tmp".into(), std::env::temp_dir()];
    let mut failed = std::io::Error::other("there is no folder for the app's private files");
    for base in bases(runtime.as_deref(), data.as_deref(), home.as_deref()) {
        match create_in(&base, &shared, label) {
            Ok(dir) => return Ok(dir),
            Err(e) => failed = e,
        }
    }
    Err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn is_empty(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().next().is_none()
    }

    #[test]
    fn the_runtime_folder_comes_before_the_data_folder() {
        let dirs = |dirs: &[&str]| dirs.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            bases(Some("/run/user/1"), Some("/data"), Some("/home/u")),
            dirs(&["/run/user/1", "/data"])
        );
        let home = dirs(&["/home/u/.local/share"]);
        assert_eq!(bases(None, None, Some("/home/u")), home);
        assert_eq!(bases(Some("run"), Some(""), Some("/home/u")), home);
        assert!(bases(None, Some("data"), None).is_empty());
    }

    #[test]
    fn a_folder_is_new_and_private_even_where_the_root_was_open() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("agent-terminal");
        let root = app.join("git");
        std::fs::create_dir_all(&root).unwrap();
        for dir in [&app, &root] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        }
        let one = create_in(tmp.path(), &[], "x").unwrap();
        let two = create_in(tmp.path(), &[], "x").unwrap();
        assert_ne!(one, two);
        for dir in [&app, &root, &one, &two] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn a_link_in_place_of_either_folder_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("git")).unwrap();
        for (base, link) in [("one", "agent-terminal/git"), ("two", "agent-terminal")] {
            let base = tmp.path().join(base);
            let link = base.join(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&elsewhere, &link).unwrap();
            assert!(create_in(&base, &[], "x").is_err(), "{}", link.display());
        }
        assert!(is_empty(&elsewhere.join("git")));
    }

    #[test]
    fn a_shared_folder_is_refused_even_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (shared, own) = (tmp.path().join("shared"), tmp.path().join("own"));
        let inside = shared.join("run");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&own).unwrap();
        symlink(&inside, own.join("link")).unwrap();
        let listed = [shared];
        for base in [&inside, &own.join("link")] {
            assert!(create_in(base, &listed, "x").is_err(), "{}", base.display());
        }
        assert!(is_empty(&inside));
        assert!(create_in(&own, &listed, "x").is_ok());
    }
}
