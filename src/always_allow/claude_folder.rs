use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::Value;

use super::git_programs::Variables;
use super::git_settings::{path_in, read, resolve, there, Proof, Unproved, MISSING, SETTINGS_CAP};
use crate::agent_proc::KEEPS_FOLDER;

const ROAMS: Unproved = Unproved("an agent that may change its folder");
const PROJECT_VARIABLES: Unproved = Unproved("variables the project sets for the agent");
const UNREADABLE: Unproved = Unproved("agent settings that cannot be read");
const FOLDERS_CAP: usize = 512;
const NAMES: [&str; 2] = ["settings.json", "settings.local.json"];

/// How the folder of a request is known.
#[derive(Debug, Clone, Default)]
pub enum Said {
    Nowhere,
    #[default]
    InRequest,
    ByClaude(Arc<ClaudeSettings>),
}

/// What the settings of one Claude process have been seen to hold since it started.
#[derive(Debug, Default)]
pub struct ClaudeSettings {
    given: Vec<String>,
    started: OnceLock<Proof<()>>,
    refused: Mutex<Option<Unproved>>,
}

impl ClaudeSettings {
    /// Returns the record of a process that was started with `given` as its settings.
    pub fn new(given: Vec<String>) -> Self {
        Self {
            given,
            ..Self::default()
        }
    }

    /// Reads the settings the process starts with, once.
    pub fn look_at_start(&self, workspace: &Path, env: &Variables) {
        self.started
            .get_or_init(|| self.note(prove(None, workspace, env, &self.given)));
    }

    /// Keeps a refusal for variables that were read, and returns what holds now.
    fn note(&self, found: Proof<()>) -> Proof<()> {
        let mut refused = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        match found {
            Err(why) if why == PROJECT_VARIABLES || why == ROAMS => {
                *refused = refused.or(Some(why));
            }
            _ => {}
        }
        refused.map_or(found, Err)
    }

    /// Proves that the process runs a command in `cwd`, with the variables it was given.
    pub(super) fn prove(&self, cwd: Option<&str>, workspace: &Path, env: &Variables) -> Proof<()> {
        self.look_at_start(workspace, env);
        self.note(prove(cwd, workspace, env, &self.given))
    }
}

/// Returns the variables settings in JSON set, or refuses text that is not settings.
fn variables(text: &[u8]) -> Proof<serde_json::Map<String, Value>> {
    let settings: Value = serde_json::from_slice(text).map_err(|_| UNREADABLE)?;
    match settings.as_object().ok_or(UNREADABLE)?.get("env") {
        None => Ok(serde_json::Map::new()),
        Some(env) => env.as_object().cloned().ok_or(UNREADABLE),
    }
}

/// Reads the variables a settings file sets, or none when there is no file.
fn variables_in(file: &Path) -> Proof<serde_json::Map<String, Value>> {
    let file = match resolve(file, true) {
        Err(Unproved(MISSING)) => return Ok(serde_json::Map::new()),
        found => found?,
    };
    variables(&read(&file, SETTINGS_CAP)?.ok_or(UNREADABLE)?)
}

/// Whether variables leave Claude in the folder it was started in.
fn keep(env: &serde_json::Map<String, Value>) -> Proof<()> {
    match env.get(KEEPS_FOLDER.0) {
        None => Ok(()),
        Some(value) if value == KEEPS_FOLDER.1 => Ok(()),
        Some(_) => Err(ROAMS),
    }
}

/// Refuses any variable a project sets for the agent.
fn none_set(env: &serde_json::Map<String, Value>) -> Proof<()> {
    match env.is_empty() {
        true => Ok(()),
        false => Err(PROJECT_VARIABLES),
    }
}

/// The folders whose settings may reach an agent, and the ones that make up its project.
struct Folders {
    all: Vec<PathBuf>,
    project: Vec<PathBuf>,
}

impl Folders {
    /// Lists `starts`, the main checkouts of their repositories, and every folder above them.
    fn above(starts: &[&Path]) -> Proof<Self> {
        let mut project: Vec<PathBuf> = Vec::new();
        for start in starts {
            project.push(start.to_path_buf());
            project.push(resolve(start, true)?);
        }
        let mut left = project.clone();
        let (mut seen, mut all) = (HashSet::new(), Vec::new());
        while let Some(start) = left.pop() {
            for folder in start.ancestors() {
                if !seen.insert(folder.to_path_buf()) {
                    continue;
                }
                if all.len() >= FOLDERS_CAP {
                    return Err(UNREADABLE);
                }
                all.push(folder.to_path_buf());
                let git = folder.join(".git");
                if there(&git)?.is_none() {
                    continue;
                }
                project.push(folder.to_path_buf());
                let mut store = resolve(&git, true)?;
                if there(&store)?.is_some_and(|meta| meta.is_file()) {
                    store = path_in(&store, b"gitdir: ")?.ok_or(UNREADABLE)?;
                }
                let shared = path_in(&store.join("commondir"), b"")?;
                let checkout = shared.as_deref().and_then(Path::parent);
                project.extend(checkout.map(Path::to_path_buf));
                left.push(store);
                left.extend(shared);
            }
        }
        Ok(Self { all, project })
    }

    /// Whether a file is one of the project's.
    fn hold(&self, file: &Path) -> bool {
        self.project.iter().any(|folder| file.starts_with(folder))
    }
}

/// Returns a path without its `.` and `..`, with no link followed.
fn as_written(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                plain.pop();
            }
            part => plain.push(part),
        }
    }
    plain
}

/// Returns the folders of Claude's own settings, by each name they go by.
fn own_folders(home: Option<&str>, chosen: Option<&str>) -> Proof<Vec<PathBuf>> {
    let chosen = chosen.filter(|dir| !dir.is_empty()).map(PathBuf::from);
    let usual = home.map(|home| Path::new(home).join(".claude"));
    let mut own: Vec<PathBuf> = chosen.into_iter().chain(usual).collect();
    let unclear = |dir: &PathBuf| {
        !dir.is_absolute() || dir.to_string_lossy().contains(char::REPLACEMENT_CHARACTER)
    };
    if own.is_empty() || own.iter().any(unclear) {
        return Err(UNREADABLE);
    }
    for dir in own.clone() {
        match resolve(&dir, true) {
            Err(Unproved(MISSING)) => {}
            found => own.push(found?),
        }
    }
    Ok(own)
}

/// Proves that each command of Claude runs in the folder it reports, with the variables it was given.
pub(super) fn prove(
    cwd: Option<&str>,
    workspace: &Path,
    env: &Variables,
    given: &[String],
) -> Proof<()> {
    let variable = |name: &str| {
        let found = env.iter().rev().find(|(n, _)| n == name);
        found.map(|(_, value)| value.as_str())
    };
    if variable(KEEPS_FOLDER.0) != Some(KEEPS_FOLDER.1) {
        return Err(ROAMS);
    }
    let own = own_folders(variable("HOME"), variable("CLAUDE_CONFIG_DIR"))?;
    let starts: Vec<&Path> = std::iter::once(workspace)
        .chain(cwd.map(Path::new))
        .collect();
    let folders = Folders::above(&starts)?;
    for settings in given {
        if settings.trim_start().starts_with('{') {
            keep(&variables(settings.as_bytes())?)?;
            continue;
        }
        let named = workspace.join(settings);
        let file = match resolve(&named, true) {
            Err(Unproved(MISSING)) => continue,
            found => found?,
        };
        let set = variables_in(&file)?;
        let of_user = own.iter().any(|dir| file.starts_with(dir));
        if !of_user && (folders.hold(&file) || folders.hold(&as_written(&named))) {
            none_set(&set)?;
        }
        keep(&set)?;
    }
    for file in crate::delegation::managed::claude_managed_files().ok_or(UNREADABLE)? {
        keep(&variables_in(&file)?)?;
    }
    for file in own.iter().flat_map(|dir| NAMES.map(|name| dir.join(name))) {
        keep(&variables_in(&file)?)?;
    }
    let settings = folders.all.iter().map(|folder| folder.join(".claude"));
    for folder in settings.filter(|folder| !own.contains(folder)) {
        for name in NAMES {
            none_set(&variables_in(&folder.join(name))?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that only a block that was read lasts for the life of the process.
    #[test]
    fn an_unreadable_file_asks_only_until_it_can_be_read() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("canon");
        let (ws, home) = (root.join("ws"), root.join("home"));
        for folder in [&ws, &home] {
            std::fs::create_dir_all(folder.join(".claude")).expect("dir");
        }
        let env = vec![
            ("HOME".to_owned(), home.to_string_lossy().into_owned()),
            (KEEPS_FOLDER.0.to_owned(), KEEPS_FOLDER.1.to_owned()),
        ];
        let file = ws.join(".claude/settings.json");
        for at_start in [true, false] {
            let seen = ClaudeSettings::default();
            let judged = || seen.prove(None, &ws, &env);
            if !at_start {
                assert_eq!(judged(), Ok(()));
            }
            std::fs::write(&file, "{\"env\":").expect("half");
            assert_eq!(judged(), Err(UNREADABLE));
            std::fs::write(&file, "{}").expect("whole");
            assert_eq!(judged(), Ok(()), "read again");
            std::fs::write(&file, r#"{"env":{"A":"x"}}"#).expect("block");
            assert_eq!(judged(), Err(PROJECT_VARIABLES));
            std::fs::remove_file(&file).expect("clean");
            assert_eq!(judged(), Err(PROJECT_VARIABLES), "kept");
        }
    }

    /// Any settings that could move Claude, or that the project uses to set variables, ask.
    #[test]
    fn settings_that_reach_claudes_variables_ask() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("canon");
        let (ws, home, tree) = (root.join("ws"), root.join("home"), root.join("tree"));
        for folder in [&ws, &home, &tree] {
            std::fs::create_dir_all(folder.join(".claude")).expect("dir");
        }
        let env = |value: &str| {
            vec![
                ("HOME".to_owned(), home.to_string_lossy().into_owned()),
                (KEEPS_FOLDER.0.to_owned(), value.to_owned()),
            ]
        };
        let cwd = tree.to_string_lossy().into_owned();
        let judged = |env: &Variables, given: &[&str]| {
            let given: Vec<String> = given.iter().map(|s| (*s).to_owned()).collect();
            prove(Some(&cwd), &ws, env, &given).is_ok()
        };
        let good = env("1");
        assert!(judged(&good, &[]));
        assert!(!judged(&env("0"), &[]));
        assert!(!judged(&good[..1], &[]), "started without the variable");

        let moves = format!("{{\"env\":{{\"{}\":\"0\"}}}}", KEEPS_FOLDER.0);
        let other = r#"{"env":{"OTHER":"x"},"model":"m"}"#;
        assert!(judged(&good, &[other]));
        assert!(!judged(&good, &[&moves]));
        assert!(judged(&good, &["no-such-file.json"]));
        std::fs::write(ws.join("given.json"), other).expect("given");
        assert!(!judged(&good, &["given.json"]), "a file of the project");
        std::fs::rename(ws.join("given.json"), root.join("given.json")).expect("move");
        assert!(judged(&good, &["../given.json"]), "a file of the user");
        for (folder, name, text, passes) in [
            (&home, "settings.json", other, true),
            (&home, "settings.local.json", other, true),
            (&home, "settings.local.json", moves.as_str(), false),
            (&home, "settings.json", moves.as_str(), false),
            (&home, "settings.json", "{", false),
            (&ws, "settings.json", r#"{"model":"m","env":{}}"#, true),
            (&ws, "settings.json", other, false),
            (&ws, "settings.local.json", other, false),
            (&ws, "settings.json", "{", false),
            (&tree, "settings.json", other, false),
        ] {
            let file = folder.join(".claude").join(name);
            std::fs::write(&file, text).expect("settings");
            assert_eq!(judged(&good, &[]), passes, "{}: {text}", file.display());
            if folder == &home && text == moves && name == "settings.json" {
                let given = file.to_string_lossy().into_owned();
                std::fs::rename(&file, ws.join("given.json")).expect("move");
                assert!(judged(&good, &[&given]));
                assert!(!judged(&good, &["given.json"]));
                continue;
            }
            std::fs::remove_file(&file).expect("clean");
        }
        std::fs::remove_file(ws.join("given.json")).expect("clean");

        let managed = root.join("managed.d");
        std::fs::create_dir(&managed).expect("dir");
        crate::delegation::managed::TEST_PATHS
            .with(|paths| *paths.borrow_mut() = (root.join("managed.json"), managed.clone()));
        for (name, text, passes) in [("1.json", other, true), ("2.json", moves.as_str(), false)] {
            std::fs::write(managed.join(name), text).expect("managed");
            assert_eq!(judged(&good, &[]), passes, "managed {name}");
        }
        std::fs::remove_file(managed.join("2.json")).expect("clean");
        std::fs::write(root.join("managed.json"), &moves).expect("managed");
        assert!(!judged(&good, &[]), "the managed file");
    }
}
