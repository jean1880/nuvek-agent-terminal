use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

const MOST_LINKS: usize = 40;
const DEFAULT_SEARCH: &str = "/usr/bin:/bin";

/// A program to start and the `PATH` it may look for others in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub path: String,
    pub search: String,
}

/// Returns whether the way to a path, with every link followed, goes through one of the folders.
fn goes_through(path: &Path, folders: &[PathBuf]) -> bool {
    let words = |path: &Path| -> VecDeque<OsString> {
        path.components()
            .map(|part| part.as_os_str().to_owned())
            .collect()
    };
    let mut left = words(path);
    let mut at = PathBuf::from("/");
    let mut links = 0;
    while let Some(word) = left.pop_front() {
        match Path::new(&word).components().next() {
            Some(Component::ParentDir) => {
                at.pop();
            }
            Some(Component::Normal(name)) => {
                let next = at.join(name);
                if folders.iter().any(|folder| next.starts_with(folder)) {
                    return true;
                }
                let Ok(to) = std::fs::read_link(&next) else {
                    at = next;
                    continue;
                };
                links += 1;
                if links > MOST_LINKS {
                    return true;
                }
                let mut way = words(&to);
                way.append(&mut left);
                left = way;
            }
            Some(Component::RootDir) => at = PathBuf::from("/"),
            _ => {}
        }
    }
    false
}

/// Returns whether a path is a file that can be run.
fn runs(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Finds the program an agent in `folder` is started with, refusing one a locked agent can change.
pub fn program(
    name: &str,
    search: Option<&str>,
    folder: &Path,
    config: &Path,
) -> Result<Program, String> {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let base = real(folder);
    let folders = [base.clone(), real(config).join("projects")];
    let search: Vec<PathBuf> = std::env::split_paths(search.unwrap_or(DEFAULT_SEARCH)).collect();
    let found = if name.contains('/') {
        Some(base.join(name))
    } else {
        let places = search.iter().map(|dir| base.join(dir).join(name));
        places.into_iter().find(|path| runs(path))
    };
    if let Some(path) = found.as_ref().filter(|path| goes_through(path, &folders)) {
        return Err(format!(
            "its program {} is in a folder a locked agent can write to; \
             install it somewhere else",
            path.display()
        ));
    }
    let kept = search
        .iter()
        .filter(|dir| dir.is_absolute() && !goes_through(dir, &folders));
    let kept = std::env::join_paths(kept).map_err(|e| format!("PATH cannot be used: {e}"))?;
    let path = found.map_or_else(
        || name.to_owned(),
        |path| path.to_string_lossy().into_owned(),
    );
    Ok(Program {
        path,
        search: kept.to_string_lossy().into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A project, a configuration folder and a folder of programs.
    struct Place {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    impl Place {
        fn new() -> Self {
            let tmp = tempfile::tempdir().expect("tmp");
            let root = std::fs::canonicalize(tmp.path()).expect("real");
            for dir in ["app/bin", "config/projects/-app", "bin"] {
                std::fs::create_dir_all(root.join(dir)).expect("dir");
            }
            Self { _tmp: tmp, root }
        }

        fn tool(&self, at: &str) {
            let at = self.root.join(at);
            std::fs::write(&at, "#!/bin/sh\n").expect("tool");
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&at, mode).expect("mode");
        }

        fn find(&self, name: &str, search: &str) -> Result<Program, String> {
            let search = search.replace('@', self.root.to_str().expect("utf-8"));
            let name = name.replace('@', self.root.to_str().expect("utf-8"));
            let (app, config) = (self.root.join("app"), self.root.join("config"));
            program(&name, Some(&search), &app, &config)
        }
    }

    #[test]
    fn a_program_a_locked_agent_can_change_is_refused() {
        let place = Place::new();
        place.tool("app/bin/claude");
        place.tool("config/projects/-app/claude");
        place.tool("bin/other");
        symlink("../app/bin/claude", place.root.join("bin/linked")).expect("link");
        symlink("../../bin/other", place.root.join("app/bin/way")).expect("link");
        symlink("../app/bin/way", place.root.join("bin/through")).expect("link");
        symlink("app/bin", place.root.join("tools")).expect("link");
        for (name, search) in [
            ("@/app/bin/claude", "/usr/bin"),
            ("bin/claude", "/usr/bin"),
            ("@/app/../app/bin/claude", "/usr/bin"),
            ("@/config/projects/-app/claude", "/usr/bin"),
            ("claude", "/nonexistent:@/app/bin:/usr/bin"),
            ("claude", "bin:/usr/bin"),
            ("@/bin/linked", "/usr/bin"),
            ("linked", "@/bin"),
            ("@/bin/through", "/usr/bin"),
            ("claude", "@/tools"),
        ] {
            assert!(place.find(name, search).is_err(), "{name} in {search}");
        }
    }

    #[test]
    fn a_program_elsewhere_is_found_and_searches_no_writable_folder() {
        let place = Place::new();
        place.tool("bin/claude");
        symlink("claude", place.root.join("bin/linked")).expect("link");
        let at = |name: &str| place.root.join(name).to_string_lossy().into_owned();
        let found = place.find("claude", "@/app/bin::.:@/bin:/usr/bin");
        let found = found.expect("found");
        assert_eq!(found.path, at("bin/claude"));
        assert_eq!(found.search, format!("{}:/usr/bin", at("bin")));
        assert_eq!(
            place.find("@/bin/linked", "").expect("found").path,
            at("bin/linked")
        );
        assert_eq!(
            place.find("missing", "@/bin").expect("kept").path,
            "missing"
        );
    }
}
