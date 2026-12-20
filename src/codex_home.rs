use std::path::PathBuf;

pub const VAR: &str = "CODEX_HOME";

/// What a Codex thread's environment is built from.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    pub inherited: Vec<(String, String)>,
    pub shell_path: Option<String>,
    pub env_file: Vec<(String, String)>,
    pub clear: Vec<String>,
}

/// The app's own environment, lossy (a non-UTF-8 variable must not panic here).
pub fn process_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// The environment a Codex thread gets, built as `AgentEnv` builds it: inherited minus
/// `clear_env` and the app's own socket variables, then the shell `PATH`, then the env file.
pub fn child_env(inputs: &Inputs) -> Vec<(String, String)> {
    let mut block: Vec<String> = inputs
        .inherited
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    crate::utils::strip_env(&mut block, &inputs.clear);
    let own = ["AGENT_TERMINAL_APPROVAL_SOCKET"];
    let mut env: Vec<(String, String)> = block
        .into_iter()
        .filter_map(|entry| {
            let (k, v) = entry.split_once('=')?;
            (!own.contains(&k)).then(|| (k.to_owned(), v.to_owned()))
        })
        .collect();
    let mut set = |key: &str, value: &str| {
        env.retain(|(k, _)| k != key);
        env.push((key.to_owned(), value.to_owned()));
    };
    if let Some(path) = &inputs.shell_path {
        set("PATH", path);
    }
    for (k, v) in &inputs.env_file {
        set(k, v);
    }
    env
}

/// The value of `key` in `env` (the last one wins), empty counting as unset.
pub fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

/// The Codex home in a thread's environment ([`child_env`]): `CODEX_HOME`, else
/// `$HOME/.codex`. `Err` says why it cannot be known (a relative value, which would depend on
/// each thread's folder; no home folder).
pub fn resolve(env: &[(String, String)]) -> Result<PathBuf, String> {
    match get(env, VAR).map(PathBuf::from) {
        Some(path) if path.is_absolute() => Ok(path),
        Some(path) => Err(format!(
            "{VAR} is set to a relative path ({}), which Codex resolves per thread",
            path.display()
        )),
        None => match get(env, "HOME").map(PathBuf::from) {
            Some(home) if home.is_absolute() => Ok(home.join(".codex")),
            _ => Err("Codex's environment has no home folder".to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn home_of(inputs: &Inputs) -> Result<PathBuf, String> {
        resolve(&child_env(inputs))
    }

    #[test]
    fn the_thread_environment_decides_not_the_gui() {
        let gui = env(&[
            ("HOME", "/home/u"),
            (VAR, "/gui/codex"),
            ("PATH", "/gui/bin"),
        ]);
        let plain = Inputs {
            inherited: env(&[("HOME", "/home/u")]),
            ..Inputs::default()
        };
        assert_eq!(home_of(&plain), Ok(PathBuf::from("/home/u/.codex")));
        let inherited = Inputs {
            inherited: gui.clone(),
            ..Inputs::default()
        };
        assert_eq!(home_of(&inherited), Ok(PathBuf::from("/gui/codex")));
        let profile = Inputs {
            inherited: gui.clone(),
            env_file: env(&[(VAR, "/profile/codex")]),
            ..Inputs::default()
        };
        assert_eq!(home_of(&profile), Ok(PathBuf::from("/profile/codex")));
        let other_home = Inputs {
            inherited: env(&[("HOME", "/home/u")]),
            env_file: env(&[("HOME", "/srv/agent")]),
            ..Inputs::default()
        };
        assert_eq!(home_of(&other_home), Ok(PathBuf::from("/srv/agent/.codex")));
        for pattern in ["CODEX_*", VAR] {
            let cleared = Inputs {
                inherited: gui.clone(),
                clear: vec![pattern.to_owned()],
                ..Inputs::default()
            };
            assert_eq!(home_of(&cleared), Ok(PathBuf::from("/home/u/.codex")));
            let child = child_env(&cleared);
            assert_eq!(get(&child, VAR), None, "the check runs without it too");
        }
        let both = Inputs {
            inherited: gui,
            env_file: env(&[(VAR, "/profile/codex")]),
            clear: vec![VAR.to_owned()],
            shell_path: Some("/shell/bin".to_owned()),
        };
        let child = child_env(&both);
        assert_eq!(resolve(&child), Ok(PathBuf::from("/profile/codex")));
        assert_eq!(get(&child, "PATH"), Some("/shell/bin"));
        let socket = Inputs {
            inherited: env(&[("AGENT_TERMINAL_APPROVAL_SOCKET", "/run/x"), ("HOME", "/h")]),
            ..Inputs::default()
        };
        assert_eq!(
            get(&child_env(&socket), "AGENT_TERMINAL_APPROVAL_SOCKET"),
            None
        );
        let empty = Inputs {
            inherited: env(&[("HOME", "/home/u"), (VAR, "")]),
            ..Inputs::default()
        };
        assert_eq!(home_of(&empty), Ok(PathBuf::from("/home/u/.codex")));
    }

    #[test]
    fn an_unknowable_home_is_an_error_not_a_guess() {
        let relative = Inputs {
            inherited: env(&[("HOME", "/h"), (VAR, "rel/codex")]),
            ..Inputs::default()
        };
        assert!(home_of(&relative).is_err());
        assert!(home_of(&Inputs::default()).is_err());
        let relative_home = Inputs {
            inherited: env(&[("HOME", "h")]),
            ..Inputs::default()
        };
        assert!(home_of(&relative_home).is_err());
    }
}
