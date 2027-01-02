use super::{host_git, QUERY_TIMEOUT_SECS, REDIRECTING_VARS};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) const OWN_MARK: &str = "agent-terminal-own";

const COUNT: &str = "GIT_CONFIG_COUNT";
const QUIET: [(&str, &str); 2] = [("core.hooksPath", "/dev/null"), ("core.fsmonitor", "false")];

/// Returns whether `dir` is in a worktree the app made for an agent of a merge queue.
fn is_own(dir: &Path) -> bool {
    let dot_git = dir
        .ancestors()
        .map(|at| at.join(".git"))
        .find(|at| std::fs::symlink_metadata(at).is_ok());
    dot_git
        .and_then(|file| std::fs::read_to_string(file).ok())
        .and_then(|held| held.strip_prefix("gitdir: ").map(|at| at.trim().to_owned()))
        .is_some_and(|admin| PathBuf::from(admin).join(OWN_MARK).is_file())
}

/// Returns the settings that start no program for a repository with these names of settings.
fn quiet(names: &[u8]) -> Vec<(String, String)> {
    let mut settings: Vec<(String, String)> = QUIET
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    for name in names.split(|b| *b == 0) {
        let name = String::from_utf8_lossy(name);
        let Some((section, _)) = name.rsplit_once('.') else {
            continue;
        };
        let off: &[(&str, &str)] = if section.starts_with("filter.") {
            &[
                ("clean", ""),
                ("smudge", ""),
                ("process", ""),
                ("required", "false"),
            ]
        } else if section.starts_with("hook.") {
            &[("enabled", "false")]
        } else {
            continue;
        };
        for (key, value) in off {
            let setting = (format!("{section}.{key}"), (*value).to_owned());
            if !settings.contains(&setting) {
                settings.push(setting);
            }
        }
    }
    settings
}

/// Returns the settings git gets in `dir`: those that start no program in a worktree of a merge's agent, else none.
pub(crate) fn settings_in(dir: &Path) -> Vec<(String, String)> {
    if !is_own(dir) {
        return Vec::new();
    }
    let mut cmd = Command::new(&host_git().program);
    cmd.args(["config", "-z", "--name-only", "--get-regexp"])
        .arg(r"^(filter|hook)\.")
        .current_dir(dir);
    for var in REDIRECTING_VARS {
        cmd.env_remove(var);
    }
    let names = match crate::exec::run_command(cmd, "git", QUERY_TIMEOUT_SECS) {
        Ok(out) => out.stdout,
        Err(why) => {
            tracing::warn!("Could not list the filters of {}: {why}", dir.display());
            Vec::new()
        }
    };
    quiet(&names)
}

/// Adds settings to those a command already gets from its environment `env` or the app's.
pub(super) fn add(cmd: &mut Command, env: &[(&str, &OsStr)], settings: &[(String, String)]) {
    if settings.is_empty() {
        return;
    }
    let given = env.iter().rev().find(|(name, _)| *name == COUNT);
    let held = given
        .map(|(_, value)| value.to_os_string())
        .or_else(|| std::env::var_os(COUNT))
        .and_then(|count| count.to_str()?.parse::<usize>().ok())
        .unwrap_or(0);
    for (n, (key, value)) in settings.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{}", held + n), key)
            .env(format!("GIT_CONFIG_VALUE_{}", held + n), value);
    }
    cmd.env(COUNT, (held + settings.len()).to_string());
}

/// Returns the environment in which a git that an agent starts itself runs no hook and no file monitor.
pub fn quiet_env() -> Vec<(String, String)> {
    crate::merge::config_env(&quiet(&[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_filter_and_hook_of_the_settings_is_turned_off_once() {
        let names =
            b"filter.a=b.c.clean\0filter.a=b.c.process\0hook.evil.command\0hook.evil.event\0";
        let settings = quiet(names);
        let of = |key: &str| {
            let found: Vec<&str> = settings
                .iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .collect();
            found.join("|")
        };
        assert_eq!(settings.len(), 7, "{settings:?}");
        assert_eq!(of("core.hooksPath"), "/dev/null");
        assert_eq!(of("filter.a=b.c.required"), "false");
        assert_eq!(of("hook.evil.enabled"), "false");
    }

    #[test]
    fn settings_follow_those_a_command_has() {
        let mut cmd = Command::new("git");
        add(&mut cmd, &[(COUNT, OsStr::new("2"))], &quiet(&[]));
        let has = |name: &str, value: &str| {
            cmd.get_envs()
                .any(|(n, v)| n == name && v == Some(OsStr::new(value)))
        };
        assert!(has("GIT_CONFIG_KEY_2", "core.hooksPath"));
        assert!(has("GIT_CONFIG_VALUE_3", "false"));
        assert!(has(COUNT, "4"));
    }
}
