use std::path::{Path, PathBuf};

use serde_json::Value;

use super::git_programs::Variables;
use super::git_settings::{read, resolve, Proof, Unproved, MISSING, SETTINGS_CAP};
use crate::agent_proc::KEEPS_FOLDER;

const ROAMS: Unproved = Unproved("an agent that may change its folder");
const PROJECT_VARIABLES: Unproved = Unproved("variables the project sets for the agent");
const UNREADABLE: Unproved = Unproved("agent settings that cannot be read");

/// How the folder of a request is known.
#[derive(Debug, Clone, Default)]
pub enum Said {
    Nowhere,
    #[default]
    InRequest,
    ByClaude {
        settings: Vec<String>,
    },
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
    let own = match variable("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(variable("HOME").ok_or(UNREADABLE)?).join(".claude"),
    };
    if !own.is_absolute() || own.to_string_lossy().contains(char::REPLACEMENT_CHARACTER) {
        return Err(UNREADABLE);
    }
    for settings in given {
        keep(&if settings.trim_start().starts_with('{') {
            variables(settings.as_bytes())?
        } else {
            variables_in(&workspace.join(settings))?
        })?;
    }
    let managed = Path::new(agent_core::delegation::sandbox::CLAUDE_MANAGED_SETTINGS);
    for file in [managed, &own.join("settings.json")] {
        keep(&variables_in(file)?)?;
    }
    for folder in std::iter::once(workspace).chain(cwd.map(Path::new)) {
        let folder = folder.join(".claude");
        for name in ["settings.json", "settings.local.json"] {
            let set = variables_in(&folder.join(name))?;
            if folder == own {
                keep(&set)?;
            } else if !set.is_empty() {
                return Err(PROJECT_VARIABLES);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        for (folder, name, text, passes) in [
            (&home, "settings.json", other, true),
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
            if folder == &home && text == moves {
                let given = file.to_string_lossy().into_owned();
                std::fs::rename(&file, ws.join("given.json")).expect("move");
                assert!(judged(&good, &[&given]));
                assert!(!judged(&good, &["given.json"]));
                continue;
            }
            std::fs::remove_file(&file).expect("clean");
        }
    }
}
