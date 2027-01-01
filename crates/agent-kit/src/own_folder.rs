use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::provider_key::private_dir;

const DIR: &str = "git";
const NAME_TRIES: u32 = 100;

/// Returns where the app's own git folders may go, best first, never a shared temporary folder.
fn places(runtime: Option<&str>, data: Option<&str>, home: Option<&str>) -> Vec<PathBuf> {
    let absolute = |dir: Option<&str>| dir.map(PathBuf::from).filter(|dir| dir.is_absolute());
    let data = absolute(data).or_else(|| Some(absolute(home)?.join(".local/share")));
    [absolute(runtime), data]
        .into_iter()
        .flatten()
        .map(|base| base.join("agent-terminal").join(DIR))
        .collect()
}

/// Creates a new empty folder in `root`, which is made private.
fn create_in(root: &Path, label: &str) -> std::io::Result<PathBuf> {
    static MADE: AtomicU64 = AtomicU64::new(0);
    if let Some(app) = root.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(app)?;
    }
    private_dir(root)?;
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

/// Creates a new empty folder of the app's own, outside what an agent's sandbox may write.
pub(crate) fn create(label: &str) -> std::io::Result<PathBuf> {
    let var = |name: &str| std::env::var(name).ok();
    let (runtime, data, home) = (var("XDG_RUNTIME_DIR"), var("XDG_DATA_HOME"), var("HOME"));
    let mut failed = std::io::Error::other("there is no folder for the app's private files");
    for root in places(runtime.as_deref(), data.as_deref(), home.as_deref()) {
        match create_in(&root, label) {
            Ok(dir) => return Ok(dir),
            Err(e) => failed = e,
        }
    }
    Err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_runtime_folder_comes_first_and_a_shared_one_never() {
        let app = |base: &str| Path::new(base).join("agent-terminal/git");
        assert_eq!(
            places(Some("/run/user/1"), Some("/data"), Some("/home/u")),
            [app("/run/user/1"), app("/data")]
        );
        assert_eq!(
            places(None, None, Some("/home/u")),
            [app("/home/u/.local/share")]
        );
        assert_eq!(
            places(Some("run"), Some(""), Some("/home/u")),
            [app("/home/u/.local/share")]
        );
        assert!(places(None, Some("data"), None).is_empty());
    }

    #[test]
    fn a_folder_is_new_and_private_even_where_the_root_was_open() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agent-terminal/git");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        let (one, two) = (
            create_in(&root, "x").unwrap(),
            create_in(&root, "x").unwrap(),
        );
        assert_ne!(one, two);
        for dir in [&root, &one, &two] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn a_link_in_place_of_the_root_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, elsewhere) = (tmp.path().join("app"), tmp.path().join("elsewhere"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, app.join("git")).unwrap();
        assert!(create_in(&app.join("git"), "x").is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }
}
