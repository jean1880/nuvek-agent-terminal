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

/// Returns whether a folder can be listed and no link in it leads through one of the folders.
fn leads_nowhere_near(dir: &Path, folders: &[PathBuf]) -> bool {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    entries.into_iter().all(|entry| {
        entry.is_ok_and(|entry| {
            entry.file_type().is_ok_and(|kind| {
                !kind.is_symlink() || !goes_through(&dir.join(entry.file_name()), folders)
            })
        })
    })
}

/// Returns the folders a locked agent in `folder` can write to, with every link followed.
fn writable(folder: &Path, config: &Path) -> [PathBuf; 2] {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    [real(folder), real(config).join("projects")]
}

/// Finds a program as [`program`] does, with a `PATH` whose folders link to nothing it can change.
pub fn program_outside(
    name: &str,
    search: Option<&str>,
    folder: &Path,
    config: &Path,
) -> Result<Program, String> {
    let found = program(name, search, folder, config)?;
    let folders = writable(folder, config);
    let kept: Vec<PathBuf> = std::env::split_paths(&found.search)
        .filter(|dir| dir.is_absolute() && leads_nowhere_near(dir, &folders))
        .collect();
    if kept.is_empty() {
        return Err("every folder on its PATH leads to files a locked agent can write".to_owned());
    }
    let kept = std::env::join_paths(kept).map_err(|e| format!("PATH cannot be used: {e}"))?;
    Ok(Program {
        path: found.path,
        search: kept.to_string_lossy().into_owned(),
    })
}

/// Finds the program an agent in `folder` is started with, refusing one a locked agent can change.
pub fn program(
    name: &str,
    search: Option<&str>,
    folder: &Path,
    config: &Path,
) -> Result<Program, String> {
    let folders = writable(folder, config);
    let base = &folders[0];
    let search: Vec<PathBuf> = std::env::split_paths(search.unwrap_or(DEFAULT_SEARCH)).collect();
    let found = if name.contains('/') {
        Some(base.join(name))
    } else {
        let places = search.iter().map(|dir| base.join(dir).join(name));
        places.into_iter().find(|path| runs(path))
    };
    let path = found.ok_or_else(|| format!("its program {name} was not found on its PATH"))?;
    if goes_through(&path, &folders) {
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
    Ok(Program {
        path: path.to_string_lossy().into_owned(),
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
    fn a_search_outside_leaves_out_folders_that_link_to_what_the_agent_can_write() {
        let place = Place::new();
        for dir in ["clean", "linked", "later", "chain"] {
            std::fs::create_dir_all(place.root.join(dir)).expect("dir");
        }
        place.tool("bin/bash");
        place.tool("app/bin/tool");
        symlink("bash", place.root.join("bin/sh")).expect("link");
        symlink("../app/bin/tool", place.root.join("linked/tool")).expect("link");
        symlink("../app/bin/not-yet", place.root.join("later/tool")).expect("link");
        symlink("../linked/tool", place.root.join("chain/tool")).expect("link");
        let at = |name: &str| place.root.join(name).to_string_lossy().into_owned();
        let find = |search: &[&str]| {
            let search: Vec<String> = search.iter().map(|name| at(name)).collect();
            let (app, config) = (place.root.join("app"), place.root.join("config"));
            program_outside("bash", Some(&search.join(":")), &app, &config)
        };
        let found = find(&["linked", "bin", "later", "chain", "missing", "clean"]).expect("found");
        assert_eq!(found.path, at("bin/bash"));
        let kept = [at("bin"), at("missing"), at("clean")].join(":");
        assert_eq!(found.search, kept);
        symlink("../app/bin/tool", place.root.join("bin/tool")).expect("link");
        assert!(find(&["bin", "linked"]).is_err(), "no folder is left");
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
        assert!(place.find("missing", "@/bin").is_err());
    }
}
