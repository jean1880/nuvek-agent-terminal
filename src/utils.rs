//! Utility functions for Agent Terminal.

use crate::config::Profile;
// Pure session-store, path and process helpers live in `agent-kit`; the app
// keeps reaching them through `crate::utils`.
pub use agent_kit::exec::run_command;
pub use agent_kit::paths::{expand_tilde, expand_tilde_with};
pub use agent_kit::sessions::{
    find_session_dir_in, find_transcript, list_sessions_in, validate_session_id, SessionSummary,
};
use std::cell::RefCell;
use std::collections::HashMap;
use tracing::{debug, info, warn};

thread_local! {
    /// Which commands were found, keyed by command name.
    ///
    /// Resolution shells out — including `$SHELL -ic`, which sources the user's
    /// rc file — so it can take seconds on a heavy interactive shell. Caching it
    /// means a second window, or reopening Settings, never pays that cost again.
    /// GTK confines the application to one thread, so a `thread_local` is
    /// process-wide in practice; resolution itself runs on a worker thread and
    /// only the result is recorded here, on the main thread.
    static COMMAND_CACHE: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

/// Whether `command` was previously found. `None` means "never looked".
pub fn cached_command_available(command: &str) -> Option<bool> {
    COMMAND_CACHE.with(|cache| cache.borrow().get(command).copied())
}

/// Records a resolution result so later lookups skip the subprocesses.
pub fn cache_command_available(command: &str, available: bool) {
    COMMAND_CACHE.with(|cache| {
        cache.borrow_mut().insert(command.to_string(), available);
    });
}

/// This running binary, as the program of an agent the app runs itself (the Local agent's
/// `--local-agent` runner). `None` when the system cannot say, which refuses the start.
pub fn own_program() -> Option<String> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
}

/// Forgets cached resolution results.
#[cfg(test)]
pub fn clear_command_cache() {
    COMMAND_CACHE.with(|cache| cache.borrow_mut().clear());
}

/// How long sourcing the user's shell rc, or a profile's env file, may take
/// before it is abandoned. Generous: a heavy rc (nvm, conda) takes seconds.
pub const SHELL_PROBE_TIMEOUT_SECS: u64 = 15;

/// The real command probe: `which`, then common install directories, then
/// `$SHELL -ic`.
///
/// Every filesystem and subprocess touch lives here so that [`resolve_profile`]
/// — the part with the actual decision logic — can be tested without spawning
/// anything or depending on what happens to be installed on the test machine.
pub struct SystemProbe {
    path: Option<String>,
    home: Option<String>,
    shell: Option<String>,
}

/// The file path in the answer of `command -v NAME` run in an interactive shell, or `None`.
///
/// An rc may print a banner first, so the answer is the last line. It counts only when it is an
/// absolute path: for an alias the shell answers `alias claude='…'` and for a function (or a
/// builtin) just the bare name, and neither is something the app can exec.
fn shell_answer_path(stdout: &str) -> Option<String> {
    let last = stdout.lines().last()?.trim();
    std::path::Path::new(last)
        .is_absolute()
        .then(|| last.to_owned())
}

impl SystemProbe {
    pub fn new(path: Option<String>, home: Option<String>, shell: Option<String>) -> Self {
        Self { path, home, shell }
    }

    fn on_path(&self, command: &str) -> Option<String> {
        let mut cmd = std::process::Command::new("which");
        cmd.arg(command);
        if let Some(path) = self.path.as_deref().filter(|p| !p.is_empty()) {
            cmd.env("PATH", path);
        }
        match cmd.output() {
            Ok(output) if output.status.success() => {
                let found = String::from_utf8_lossy(&output.stdout).trim().to_string();
                info!("{command} found via 'which' at {found}");
                Some(found).filter(|f| !f.is_empty())
            }
            _ => None,
        }
    }

    /// Absolute locations checked before falling back to the interactive shell.
    fn candidate_paths(&self, command: &str) -> Vec<String> {
        let home = self.home.as_deref().unwrap_or_default();
        vec![
            format!("/usr/bin/{command}"),
            format!("/usr/local/bin/{command}"),
            format!("{home}/.local/bin/{command}"),
            format!("{home}/.npm-global/bin/{command}"),
            format!("{home}/bin/{command}"),
        ]
    }

    /// Does the user's interactive shell know `command`?
    ///
    /// The expensive check, and the last resort: it sources the user's rc file,
    /// which is how nvm- and asdf-managed commands are found at all.
    ///
    /// Bounded by [`SHELL_PROBE_TIMEOUT_SECS`]: an rc that blocks — on the
    /// network, a keychain prompt — would otherwise leave the window on its
    /// "Starting up…" page forever.
    fn known_to_interactive_shell(&self, command: &str) -> Option<String> {
        let shell = self.shell.as_deref().unwrap_or("/bin/sh");
        let mut cmd = std::process::Command::new(shell);
        // Single-quoted, so a name with a space or a `$` is looked up as
        // written. Spliced rather than passed as "$1": fish takes extra -c
        // arguments as $argv and has no $1, and single quotes mean the same
        // thing in sh, bash, zsh and fish.
        cmd.args(["-ic", &format!("command -v {}", shell_quote(command))]);
        if let Some(path) = self.path.as_deref().filter(|p| !p.is_empty()) {
            cmd.env("PATH", path);
        }
        match run_command(cmd, shell, SHELL_PROBE_TIMEOUT_SECS) {
            Ok(output) if output.status.success() => {
                let found = shell_answer_path(&String::from_utf8_lossy(&output.stdout));
                match &found {
                    Some(path) => info!("{command} found via shell -ic at {path}"),
                    None => info!("{command} is known to the shell but is not a file"),
                }
                found
            }
            Ok(_) => None,
            Err(reason) => {
                warn!("Interactive shell check for {command} gave up: {reason}");
                None
            }
        }
    }

    /// Whether `command` can be launched, checked in increasing order of cost.
    pub fn command_available(&self, command: &str) -> bool {
        self.locate(command).is_some()
    }

    /// Where `command` runs from, by the same checks as [`Self::command_available`]. A
    /// command found only by the interactive shell (an nvm install) is not on the app's own
    /// PATH, so a process the app spawns directly needs this path rather than the name.
    pub fn locate(&self, command: &str) -> Option<String> {
        debug!("Resolving command {command}");

        // A name that starts with `-` would be read as an option by `which` and the shell.
        if command.is_empty() || command.starts_with('-') {
            return None;
        }

        if let Some(found) = self.on_path(command) {
            return Some(found);
        }

        for path in self.candidate_paths(command) {
            if is_executable_file(&path) {
                debug!("{command} found at {path}");
                return Some(path);
            }
        }

        if let Some(found) = self.known_to_interactive_shell(command) {
            return Some(found);
        }

        warn!("{command} not found after all checks");
        None
    }
}

/// Whether `path` is a regular file (symlinks followed) with an execute bit set. A directory or
/// a plain file at a candidate location is not a launchable command.
fn is_executable_file(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    !path.is_empty()
        && std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Picks the profile to launch.
///
/// `preferred` names an explicit choice; when it is absent, or names a profile
/// whose command is not installed, the first installed profile wins — the
/// behaviour the old `CliClient::Auto` had. Returns `None` when nothing at all
/// is available, which is what drives the welcome screen.
///
/// `available` is passed in rather than called directly so this can be tested
/// against a fake without touching the filesystem or spawning a shell.
pub fn resolve_profile<'a, F>(
    profiles: &'a [Profile],
    preferred: Option<&str>,
    mut available: F,
) -> Option<&'a Profile>
where
    F: FnMut(&str) -> bool,
{
    if let Some(name) = preferred {
        match profiles.iter().find(|p| p.name == name) {
            Some(profile) if available(&profile.command) => return Some(profile),
            Some(profile) => warn!(
                "Preferred profile '{}' is selected but '{}' is not installed; falling back",
                profile.name, profile.command
            ),
            None => warn!("Preferred profile '{name}' is not in the profile list"),
        }
    }

    profiles.iter().find(|p| available(&p.command)).or_else(|| {
        // An agent the app runs itself (a Local server) has no command to find, but is still a
        // way to work: last, since the active profile also opens terminal tabs, which it cannot.
        profiles.iter().find(|p| {
            !p.disabled
                && crate::config::profile_driver(p)
                    .is_some_and(agent_core::adapter::Driver::is_built_in)
        })
    })
}

/// Reads the exported environment produced by sourcing `path`.
///
/// The old "startup script" setting fed its output into the TTY, which is why it
/// had to be removed: anything written before `exec` disrupts the CLI's terminal
/// handshake. Sourcing in a detached subshell and harvesting only the resulting
/// environment gets the useful half of that idea without the harmful half.
///
/// Failures are logged and returned, so a caller that must bind an exact profile can refuse a
/// failed source instead of silently using the application's environment. Errors contain no
/// values.
pub fn load_env_file_checked(path: &str) -> Result<Vec<(String, String)>, String> {
    load_env_file_inner(path, &[])
}

/// Like [`load_env_file_checked`] for a profile with `clear_env` patterns. The session strips
/// those variables from the inherited environment before applying the file, so an export equal
/// to the inherited value is still needed there and is kept when its name matches a pattern.
pub fn load_env_file_for_profile(
    path: &str,
    clear_env: &[String],
) -> Result<Vec<(String, String)>, String> {
    load_env_file_inner(path, clear_env)
}

fn load_env_file_inner(path: &str, clear_env: &[String]) -> Result<Vec<(String, String)>, String> {
    // Expanded here: the path is passed to the shell quoted, so a leading `~`
    // would otherwise be taken literally.
    let path = expand_tilde(path);
    let path = path.as_str();

    // `env -0` so values containing newlines survive; `set -a` so assignments
    // without an explicit `export` are still exported.
    // Bounded, like the shell probe: the tab waits on this before spawning,
    // so a file that blocks would leave it on its loading screen for good.
    // `vars_os`: `vars` panics on a variable that is not valid Unicode.
    let inherited: std::collections::HashMap<std::ffi::OsString, std::ffi::OsString> =
        std::env::vars_os().collect();
    // The inherited variables a `clear_env` pattern names are unset in the shell before the file
    // runs, so one that is present afterwards was set by the file, even to its inherited value.
    // Passed as positional arguments, never spliced into the script.
    let cleared: Vec<&str> = inherited
        .keys()
        .filter_map(|k| k.to_str())
        .filter(|k| clear_env.iter().any(|p| matches_clear_pattern(k, p)))
        .collect();
    let mut cmd = std::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(
            r#"p=$1; shift; for k in "$@"; do command unset "$k" 2>/dev/null || :; done; set -a; . "$p" >/dev/null 2>&1 || exit 1; env -0"#,
        )
        .arg("sh")
        .arg(path)
        .args(&cleared);
    let output = match run_command(cmd, "/bin/sh", SHELL_PROBE_TIMEOUT_SECS) {
        Ok(output) if output.status.success() => output,
        Ok(_) => {
            warn!("Env file {path} could not be sourced; ignoring it");
            return Err("the selected environment file could not be sourced".into());
        }
        Err(reason) => {
            warn!("Reading env file {path} failed: {reason}; ignoring it");
            return Err("the selected environment file could not be read".into());
        }
    };

    // `env` dumps the WHOLE environment, most of which the subshell simply
    // inherited from us. Returning all of it would append a hundred redundant
    // entries to every session's environment block and, since these are logged,
    // would name every variable the user happens to have set — secrets included.
    // Only what the file actually added or changed is of any interest.
    // Compared as raw bytes, never decoded lossily. A changed entry that is not valid UTF-8 can
    // not be carried as a `String`, so it is dropped with a warning rather than altered.
    use std::os::unix::ffi::OsStrExt;
    let mut changed = Vec::new();
    for entry in output.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some(eq) = entry.iter().position(|b| *b == b'=') else {
            continue;
        };
        let (key, value) = (&entry[..eq], &entry[eq + 1..]);
        let Ok(key) = std::str::from_utf8(key) else {
            warn!("Env file {path} sets a variable whose name is not UTF-8; skipping it");
            continue;
        };
        // Bookkeeping the shell itself rewrites; never meaningful here.
        const SHELL_NOISE: [&str; 4] = ["_", "SHLVL", "PWD", "OLDPWD"];
        if SHELL_NOISE.contains(&key) {
            continue;
        }
        let cleared = clear_env.iter().any(|p| matches_clear_pattern(key, p));
        let same = inherited
            .get(std::ffi::OsStr::new(key))
            .is_some_and(|v| v.as_os_str() == std::ffi::OsStr::from_bytes(value));
        if same && !cleared {
            continue;
        }
        match std::str::from_utf8(value) {
            Ok(value) => changed.push((key.to_string(), value.to_string())),
            Err(_) => warn!("Env file {path} sets {key} to a value that is not UTF-8; skipping it"),
        }
    }
    Ok(changed)
}

/// Marks the line carrying the shell's `PATH`, so whatever an rc prints first is skipped.
const SHELL_PATH_MARKER: &str = "agent-terminal-path=";

/// Only an answer is kept: a shell that timed out or said nothing is asked again next time (the
/// agent scan re-runs on focus after a minute), so one slow login does not stick for the session.
static SHELL_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The `PATH` the user's interactive shell builds, which is the one their agents and indicator
/// commands expect. A desktop launch inherits the session's `PATH`, which lacks what the rc adds
/// (`~/.local/bin`, nvm), so a tool an agent runs or an indicator's bare command was
/// "not found" although the user's terminal finds it. `None` when the shell could not say;
/// callers then keep the inherited `PATH`.
///
/// Blocking on the first call (it sources the rc, bounded by [`SHELL_PROBE_TIMEOUT_SECS`]): call
/// it off the main thread, and use [`known_shell_path`] there.
pub fn shell_path() -> Option<&'static str> {
    if let Some(path) = SHELL_PATH.get() {
        return Some(path);
    }
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty())?;
    let mut cmd = std::process::Command::new(&shell);
    cmd.args([
        "-ic",
        &format!("printf '\\n{SHELL_PATH_MARKER}%s\\n' \"$PATH\""),
    ]);
    let path = match run_command(cmd, &shell, SHELL_PROBE_TIMEOUT_SECS) {
        Ok(output) => parse_shell_path(&String::from_utf8_lossy(&output.stdout)),
        Err(reason) => {
            warn!("Reading the shell's PATH gave up: {reason}; keeping the inherited one");
            return None;
        }
    };
    let Some(path) = path else {
        warn!("{shell} did not report a PATH; keeping the inherited one");
        return None;
    };
    // Two first callers may both ask; the first answer stored wins.
    let path = SHELL_PATH.get_or_init(|| path);
    info!("Agents and indicators run with the shell's PATH: {path}");
    Some(path)
}

/// [`shell_path`] if it has been read already; never blocks. The agent scan reads it before any
/// agent is Ready, so every agent spawn sees it.
pub fn known_shell_path() -> Option<&'static str> {
    SHELL_PATH.get().map(String::as_str)
}

/// The `PATH` in the shell's answer: the last marked line, as an rc may print a banner first.
fn parse_shell_path(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .find_map(|line| line.trim_end().strip_prefix(SHELL_PATH_MARKER))
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

/// Whether `name` matches a `clear_env` pattern.
///
/// Exact match, or prefix match when the pattern ends in `*`. Nothing fancier:
/// environment variable names are simple, and a real glob would invite patterns
/// whose blast radius is hard to reason about in a config file.
fn matches_clear_pattern(name: &str, pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

/// Removes the configured variables from a `KEY=VALUE` environment block.
///
/// Returns the names removed, so the caller can log what it did — silently
/// dropping a variable someone deliberately exported would be its own kind of
/// mystery.
pub fn strip_env(env: &mut Vec<String>, patterns: &[String]) -> Vec<String> {
    if patterns.is_empty() {
        return Vec::new();
    }

    let mut removed = Vec::new();
    env.retain(|entry| {
        // An entry without '=' is malformed; leave it rather than guess.
        let Some((name, _)) = entry.split_once('=') else {
            return true;
        };
        if patterns.iter().any(|p| matches_clear_pattern(name, p)) {
            removed.push(name.to_string());
            false
        } else {
            true
        }
    });
    removed
}

/// What an indicator found.
///
/// Three states, not two. The predecessor had only ok/warn, so a source it could
/// not read fell into "ok" and the header reported a healthy system it had never
/// actually checked. `Unknown` exists so that failure can never again be
/// mistaken for health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndicatorState {
    Ok { detail: String },
    Warn { detail: String },
    Unknown { reason: String },
}

impl IndicatorState {
    /// The detail text to show when the indicator is clicked.
    pub fn detail(&self) -> &str {
        match self {
            IndicatorState::Ok { detail } => detail,
            IndicatorState::Warn { detail } => detail,
            IndicatorState::Unknown { reason } => reason,
        }
    }
}

/// Reads an indicator's source. Blocking — callers must run it off the main
/// thread, for the same reason CLI resolution does.
pub fn read_indicator(source: &crate::config::IndicatorSource) -> IndicatorState {
    // The user's shell PATH, so a bare command their terminal finds is found here too.
    let search = shell_path()
        .map(str::to_owned)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    read_indicator_with(source, &search)
}

/// [`read_indicator`], looking commands up in `search` (a `PATH` value).
fn read_indicator_with(source: &crate::config::IndicatorSource, search: &str) -> IndicatorState {
    match source {
        crate::config::IndicatorSource::File { path } => {
            let path = &expand_tilde(path);
            match std::fs::read_to_string(path) {
                Ok(content) => {
                    if content.lines().any(|line| !line.trim().is_empty()) {
                        IndicatorState::Warn { detail: content }
                    } else {
                        IndicatorState::Ok {
                            detail: String::new(),
                        }
                    }
                }
                Err(err) => IndicatorState::Unknown {
                    reason: format!("Could not read {path}: {err}"),
                },
            }
        }
        crate::config::IndicatorSource::Command { argv, timeout_secs } => {
            let Some((command, args)) = argv.split_first() else {
                return IndicatorState::Unknown {
                    reason: "Indicator command is empty".to_string(),
                };
            };
            run_with_timeout(command, args, *timeout_secs, search)
        }
    }
}

/// Runs a command, giving up after `timeout_secs`.
///
/// A configured command is arbitrary and may hang; without a bound it would tie
/// up a worker thread for the life of the process.
fn run_with_timeout(
    command: &str,
    args: &[String],
    timeout_secs: u64,
    search: &str,
) -> IndicatorState {
    if !command_exists(command, search) {
        return IndicatorState::Unknown {
            reason: missing_command_guide(
                command,
                &crate::config::TerminalConfig::config_path()
                    .display()
                    .to_string(),
            ),
        };
    }
    let mut cmd = std::process::Command::new(command);
    cmd.args(args).env("PATH", search);
    match run_command(cmd, command, timeout_secs) {
        Ok(output) if output.status.success() => {
            let detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
            IndicatorState::Ok { detail }
        }
        Ok(output) => {
            let mut detail = String::from_utf8_lossy(&output.stdout).to_string();
            if detail.trim().is_empty() {
                detail = String::from_utf8_lossy(&output.stderr).to_string();
            }
            if detail.trim().is_empty() {
                detail = format!("{command} exited with {}", output.status);
            }
            IndicatorState::Warn { detail }
        }
        Err(reason) => IndicatorState::Unknown { reason },
    }
}

/// Whether `command` names an executable file: as a path when it has a `/`, else in a directory
/// of `search`.
fn command_exists(command: &str, search: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &std::path::Path| {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if command.contains('/') {
        return executable(std::path::Path::new(&expand_tilde(command)));
    }
    std::env::split_paths(search).any(|dir| executable(&dir.join(command)))
}

/// What an indicator whose command is missing shows when clicked: how to set it up, not an
/// `os error 2`.
fn missing_command_guide(command: &str, config_path: &str) -> String {
    format!(
        "{command} is not installed, or it is not on your shell's PATH.\n\n\
         To set this indicator up, either:\n\
         • install {command} so that `command -v {command}` finds it in a terminal, or\n\
         • put its full path as the first `argv` entry of this indicator in {config_path}.\n\n\
         To drop the indicator instead, remove its entry from `indicators` in that file. \
         Restart Agent Terminal to check again."
    )
}

/// Resolves the working directory to use, handling ~ expansion and fallback to home.
///
/// A path that exists but is not a directory falls back too: the spawn would
/// otherwise fail on it.
pub fn resolve_working_directory(starting_dir: &str, home_dir: &str) -> String {
    let work_dir = expand_tilde_with(starting_dir, home_dir);
    if work_dir.is_empty() {
        return home_dir.to_string();
    }
    if std::path::Path::new(&work_dir).is_dir() {
        work_dir
    } else {
        warn!("Starting directory '{work_dir}' is not a directory, falling back to home directory");
        home_dir.to_string()
    }
}

/// The folders a new chat thread could start in, from the most to the least specific (see
/// [`resolve_new_thread_dir`]). Each is as configured or picked (`~` not yet expanded).
#[derive(Debug, Clone, Copy, Default)]
pub struct NewThreadDirs<'a> {
    /// A folder the user picked for this thread (a folder picker, a worktree, a folder's row, a
    /// fork of a thread in it). Never replaced: a missing one refuses the thread.
    pub explicit: Option<&'a str>,
    /// The folder of a profile the user explicitly chose for this thread.
    pub chosen_profile: Option<&'a str>,
    /// The folder of the page in view.
    pub current: Option<&'a str>,
    /// The folder of the agent's own profile (Settings → Agents), when nothing more specific is.
    pub agent_profile: Option<&'a str>,
    /// The configured starting directory; blank means home.
    pub starting: &'a str,
}

/// Which of [`NewThreadDirs`] a new thread starts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewThreadDirSource {
    Explicit,
    ChosenProfile,
    Current,
    AgentProfile,
    Starting,
    Home,
}

/// Where a new thread starts, from [`resolve_new_thread_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThreadDir {
    pub dir: String,
    pub source: NewThreadDirSource,
    /// The starting directory was set but is missing: the thread started in home instead, and
    /// the user is told so.
    pub missing_start: Option<String>,
}

/// The one rule for a new chat thread's folder: the explicit folder, else the folder of a
/// profile explicitly chosen, else the page in view's, else the agent's own profile's, else the
/// starting directory, else home. A folder that is gone is passed over (a removed worktree, most
/// often), except an explicit one: that is refused (`Err` with the expanded path) rather than
/// silently replaced. Blocking (`is_dir` stats the disk): run it off the main thread.
pub fn resolve_new_thread_dir(
    dirs: &NewThreadDirs<'_>,
    home: &str,
    is_dir: impl Fn(&str) -> bool,
) -> Result<NewThreadDir, String> {
    let expand = |d: &str| {
        // Blank is no folder; anything else is taken as written (a name may end in a space).
        (!d.trim().is_empty()).then(|| expand_tilde_with(d, home))
    };
    let found = |dir: String, source| NewThreadDir {
        dir,
        source,
        missing_start: None,
    };
    if let Some(explicit) = dirs.explicit.and_then(expand) {
        return if is_dir(&explicit) {
            Ok(found(explicit, NewThreadDirSource::Explicit))
        } else {
            Err(explicit)
        };
    }
    let candidates = [
        (dirs.chosen_profile, NewThreadDirSource::ChosenProfile),
        (dirs.current, NewThreadDirSource::Current),
        (dirs.agent_profile, NewThreadDirSource::AgentProfile),
    ];
    for (dir, source) in candidates {
        if let Some(dir) = dir.and_then(expand) {
            if is_dir(&dir) {
                return Ok(found(dir, source));
            }
            warn!("New thread: {dir} is not a directory; trying the next folder");
        }
    }
    match expand(dirs.starting) {
        Some(start) if is_dir(&start) => Ok(found(start, NewThreadDirSource::Starting)),
        Some(start) => {
            warn!(
                "Starting directory '{start}' is not a directory, falling back to home directory"
            );
            Ok(NewThreadDir {
                dir: home.to_string(),
                source: NewThreadDirSource::Home,
                missing_start: Some(start),
            })
        }
        None => Ok(found(home.to_string(), NewThreadDirSource::Home)),
    }
}

/// Quotes an argument for safe inclusion in the single shell command string.
///
/// The command is handed to `$SHELL -ic`, so a profile carrying an argument with
/// a space, a quote, or a `$` would otherwise be re-split or expanded by that
/// shell. Single quotes suppress all expansion; an embedded single quote is
/// closed, escaped and reopened.
pub fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// The argv that resumes `session_id` with `profile`, or `None` when the
/// profile declares no way to resume.
///
/// The ID is substituted into the profile's `resume_args` rather than simply
/// appended, because CLIs disagree on the shape (`--resume <id>`,
/// `resume <id>`, `--session=<id>`).
pub fn resume_argv(profile: &Profile, session_id: &str) -> Option<Vec<String>> {
    if !profile.can_resume() {
        return None;
    }
    let mut argv = profile.argv();
    argv.extend(fill(profile.resume_args.as_deref()?, "{id}", session_id));
    Some(argv)
}

/// Renders how long ago something happened, for a list row.
pub fn describe_age(elapsed: std::time::Duration) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    match elapsed.as_secs() {
        s if s < MINUTE => "just now".to_string(),
        s if s < HOUR => format!("{} min ago", s / MINUTE),
        s if s < DAY => format!("{} h ago", s / HOUR),
        s if s < 2 * DAY => "yesterday".to_string(),
        s if s < 60 * DAY => format!("{} days ago", s / DAY),
        s => format!("{} months ago", s / (30 * DAY)),
    }
}

/// Shortens a path under `home` to `~/…` for display.
pub fn tildify(path: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return path.to_string();
    }
    match path.strip_prefix(home) {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// How a session starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Launch<'a> {
    /// A new session, as the profile's plain argv.
    #[default]
    Fresh,
    /// Resume an existing session. Excludes everything else: a resumed
    /// session already has its ID and its conversation.
    Resume(&'a str),
    /// A new session, optionally under an ID the terminal chose (only if the
    /// profile can pin one) and with an initial prompt (only if it can take one).
    New {
        session_id: Option<&'a str>,
        prompt: Option<&'a str>,
    },
}

/// Substitutes `value` for `placeholder` in each template argument.
///
/// Whole-argument values only ever land inside one argv entry, and every entry
/// is shell-quoted afterwards, so a value cannot become a second argument or a
/// shell construct.
fn fill(template: &[String], placeholder: &str, value: &str) -> Vec<String> {
    template
        .iter()
        .map(|arg| arg.replace(placeholder, value))
        .collect()
}

/// The argv that starts `launch` with `profile`, command first.
fn launch_argv(profile: &Profile, launch: Launch<'_>) -> Vec<String> {
    match launch {
        Launch::Fresh => profile.argv(),
        Launch::Resume(id) => resume_argv(profile, id).unwrap_or_else(|| {
            warn!(
                "Profile '{}' cannot resume sessions; starting a new one",
                profile.name
            );
            profile.argv()
        }),
        Launch::New { session_id, prompt } => {
            let mut argv = profile.argv();
            if let (Some(id), Some(args)) = (session_id, profile.session_id_args.as_deref()) {
                argv.extend(fill(args, "{id}", id));
            }
            match (prompt, profile.prompt_args.as_deref()) {
                (Some(prompt), Some(args)) if !args.is_empty() => {
                    argv.extend(fill(args, "{prompt}", prompt));
                }
                (Some(_), _) => warn!(
                    "Profile '{}' cannot take an initial prompt; starting without it",
                    profile.name
                ),
                (None, _) => {}
            }
            argv
        }
    }
}

/// Determines the startup command for a profile.
///
/// A profile that cannot do what `launch` asks — resume, or take a prompt —
/// starts a plain session with a warning. Callers are expected to pick a
/// capable profile first; this is only the safety net.
#[cfg(test)]
pub fn get_startup_command(profile: Option<&Profile>, launch: Launch<'_>) -> Vec<String> {
    exec_command(startup_argv(profile, launch).as_deref())
}

/// The argv a terminal tab of `profile` runs for `launch`, before it is made a shell command
/// ([`exec_command`]); `None` without a profile (the user's own shell). Kept apart so a tab can
/// bind its key file into it first.
pub fn startup_argv(profile: Option<&Profile>, launch: Launch<'_>) -> Option<Vec<String>> {
    profile.map(|profile| launch_argv(profile, launch))
}

/// The `$SHELL` arguments that `exec` `argv` (from [`startup_argv`]), each element shell-quoted;
/// with none, the user's own shell.
pub fn exec_command(argv: Option<&[String]>) -> Vec<String> {
    match argv {
        Some(argv) => {
            // `exec` is critical: it replaces the wrapping interactive shell with the
            // CLI so the CLI directly owns the controlling terminal (session leader).
            // Without it, `zsh -ic "claude"` runs claude as a *child job* of the shell,
            // and Claude Code comes up degraded — no status line, CLAUDE.md not loaded,
            // settings/folder-trust not persisted.
            //
            // Nothing is emitted before the exec: banner or `clear` output written to
            // the TTY at this point disrupts the CLI's initial terminal handshake.
            // A profile's env_file contributes environment instead, merged into the
            // spawn environment rather than sourced into the terminal.
            let argv: Vec<String> = argv.iter().map(|a| shell_quote(a)).collect();
            vec!["-ic".to_string(), format!("exec {}", argv.join(" "))]
        }
        // The shell itself (`$0`, the program spawned), not `$SHELL`: that may be unset, and a
        // bare `exec` returns at once, ending the session.
        None => vec!["-ic".to_string(), "exec \"$0\"".to_string()],
    }
}

/// The model server a terminal tab of `profile` must run on: its provider and agent, `None` for a
/// profile with none (or with no chat agent, which a provider means nothing to).
pub fn terminal_provider(
    profile: &Profile,
) -> Option<(
    agent_core::provider::ModelProvider,
    agent_core::adapter::Driver,
)> {
    Some((
        profile.provider.clone()?,
        crate::config::profile_driver(profile)?,
    ))
}

/// `profile` with its model provider's arguments after its own, for a terminal tab's command
/// line. An `Err` refuses the tab: it never starts on the vendor's models.
///
/// With a key variable, Claude's key helper is left for the spawn to bind to the tab's key file
/// (`agent_proc::write_key_file`): a command line still holding it never starts.
pub fn with_provider_args(profile: &Profile, model: Option<&str>) -> Result<Profile, String> {
    let mut profile = profile.clone();
    if crate::config::profile_driver(&profile).is_some_and(agent_core::adapter::Driver::is_built_in)
    {
        return Err("The Local agent runs in a chat thread, not a terminal tab.".to_owned());
    }
    if let Some((provider, driver)) = terminal_provider(&profile) {
        let label = provider.kind.label();
        let mut args = provider
            .args(driver)
            .map_err(|why| format!("Cannot start on {label}: {why}."))?;
        // The CLI is told its model: left to itself it starts on its own setting, which names
        // a vendor model the server does not have.
        let model = model.filter(|m| !m.trim().is_empty()).ok_or_else(|| {
            format!(
                "Cannot start on {label}: it has listed no model yet. Pick a Default Model for \
                 this profile, or try again once its models are listed."
            )
        })?;
        agent_core::provider::bind_thread_model_args(&mut args, Some(model));
        // A `--settings` of the profile's own is merged under Claude's overlay, never dropped.
        profile.args = agent_core::provider::with_profile_settings(&profile.args, args)
            .map_err(|why| format!("Cannot start on {label}: {why}"))?;
        profile
            .args
            .extend(agent_core::provider::model_args(driver, model));
    }
    Ok(profile)
}

/// What a terminal tab takes from its profile's env file (`read`): its variables, or none when
/// it cannot be read. A tab on a model server (`on_provider`) refuses to start instead: the file
/// may hold the server's key or the settings the profile needs there.
pub fn terminal_env_file(
    read: Result<Vec<(String, String)>, String>,
    on_provider: bool,
) -> Result<Vec<(String, String)>, String> {
    match read {
        Ok(vars) => Ok(vars),
        Err(why) if on_provider => Err(format!("Cannot start on the model server: {why}.")),
        Err(why) => {
            warn!("Starting the terminal without its environment file: {why}");
            Ok(Vec::new())
        }
    }
}

/// The prefix of the private names a terminal tab's provider values reach its shell under.
const PROVIDER_ENV_PREFIX: &str = "__AT_PROVIDER_";

/// Whether `shell` (`$SHELL`, a path) runs `-c` text in POSIX syntax, where `unset` and
/// `export` are builtins. fish, csh and the like do not.
fn posix_shell(shell: &str) -> bool {
    let name = shell.rsplit('/').next().unwrap_or(shell);
    matches!(
        name,
        "sh" | "ash" | "bash" | "dash" | "ksh" | "ksh93" | "mksh" | "oksh" | "yash" | "zsh"
    )
}

/// Applies a terminal tab's model provider to its environment block (`NAME=value` entries,
/// later ones winning) and returns the shell text that finishes the job, to put before the
/// startup command's `exec`. The key comes from the block and the vendor's own variables go;
/// the provider's values, with Claude's own model names bound to `model` (the profile's default:
/// the one the tab's CLI starts on), are added under private names ([`PROVIDER_ENV_PREFIX`]).
///
/// `$SHELL -ic` runs the user's rc after the block is in place, and an rc may export the
/// vendor's variables again. So the returned text, run after the rc, unsets the vendor's
/// variables, copies each private value into its real name and unsets the private names. It is
/// builtins and variable names only, never a value (the key never reaches argv), and writes
/// nothing to the terminal. Empty when the provider sets no variable (Codex takes its provider
/// on the command line). An `Err` refuses the tab, also when `shell` is not a POSIX shell.
///
/// The key itself is not among them: it is returned beside the text, for the tab's key file,
/// which Claude's key helper reads; neither the shell nor the CLI ever has it.
pub fn apply_provider_env(
    provider: &agent_core::provider::ModelProvider,
    driver: agent_core::adapter::Driver,
    model: Option<&str>,
    shell: &str,
    env: &mut Vec<String>,
) -> Result<(String, Option<String>), String> {
    let value_of = |env: &[String], name: &str| {
        let prefix = format!("{name}=");
        env.iter()
            .rev()
            .find_map(|e| e.strip_prefix(&prefix).map(str::to_owned))
    };
    let key = provider
        .key_env()
        .ok()
        .flatten()
        .and_then(|name| value_of(env, name));
    let mut launch = provider
        .launch(driver, key.as_deref())
        .map_err(|why| format!("Cannot start on {}: {why}.", provider.kind.label()))?;
    agent_core::provider::bind_thread_model(&mut launch.env, model);
    // The key goes to the tab's key file, never into its shell or the CLI's environment.
    let key = launch
        .env
        .iter()
        .position(|(k, _)| k == agent_core::provider::CLAUDE_KEY_VAR)
        .map(|at| launch.env.remove(at).1);
    let label = provider.kind.label();
    if launch.env.is_empty() && launch.unset.is_empty() {
        return Ok((String::new(), key));
    }
    if !posix_shell(shell) {
        return Err(format!(
            "Cannot start on {label}: a terminal tab on a model server needs sh, bash, zsh or \
             another POSIX shell as $SHELL, not {shell}. Open it as a chat thread instead."
        ));
    }
    let names_ok = launch
        .unset
        .iter()
        .chain(launch.env.iter().map(|(k, _)| k))
        .all(|name| agent_core::provider::valid_env_name(name));
    if !names_ok {
        return Err(format!(
            "Cannot start on {label}: a variable name it sets is not one."
        ));
    }
    env.retain(|e| {
        e.split_once('=').is_none_or(|(k, _)| {
            !k.starts_with(PROVIDER_ENV_PREFIX) && !launch.unset.iter().any(|name| name == k)
        })
    });
    let mut prelude = String::new();
    if !launch.unset.is_empty() {
        prelude.push_str(&format!("unset {}; ", launch.unset.join(" ")));
    }
    let mut private = Vec::new();
    for (name, value) in launch.env {
        let hidden = format!("{PROVIDER_ENV_PREFIX}{name}");
        prelude.push_str(&format!("export {name}=\"${{{hidden}}}\"; "));
        env.push(format!("{hidden}={value}"));
        private.push(hidden);
    }
    if !private.is_empty() {
        prelude.push_str(&format!("unset {}; ", private.join(" ")));
    }
    Ok((prelude, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminal_tab_on_a_model_server_runs_on_it_or_not_at_all() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let on = |kind, key: Option<&str>| Profile {
            provider: Some(ModelProvider {
                kind,
                base_url: Some("http://gw:4000".into()),
                api_key_env: key.map(Into::into),
            }),
            ..crate::config::new_agent_profile(agent_core::adapter::Driver::Codex)
        };
        let codex = with_provider_args(
            &on(ProviderKind::LiteLlm, Some("GW_KEY")),
            Some("qwen3-coder"),
        )
        .unwrap();
        assert!(codex
            .args
            .contains(&"model_provider=\"agent_terminal\"".to_owned()));
        let command = get_startup_command(Some(&codex), Launch::Fresh);
        assert!(
            command[1].contains("model_providers.agent_terminal.base_url"),
            "{command:?}"
        );
        // The CLI is told its model, also when resuming (Codex's `-m` precedes `resume`).
        assert!(command[1].contains("'-m' 'qwen3-coder'"), "{command:?}");
        let resumed = get_startup_command(Some(&codex), Launch::Resume("abc"));
        assert!(resumed[1].contains("'-m' 'qwen3-coder'"), "{resumed:?}");
        // No model known: refused, never left to the CLI's own (vendor) setting.
        assert!(with_provider_args(&on(ProviderKind::Ollama, None), None).is_err());
        // Claude's settings overlay names the tab's model.
        let claude = with_provider_args(
            &Profile {
                command: "claude".into(),
                driver: None,
                ..on(ProviderKind::Ollama, None)
            },
            Some("qwen3-coder"),
        )
        .unwrap();
        let at = claude.args.iter().position(|a| a == "--settings").unwrap();
        let overlay = &claude.args[at + 1];
        assert!(
            overlay.contains("\"ANTHROPIC_MODEL\":\"qwen3-coder\""),
            "{overlay}"
        );
        assert!(!overlay.contains(agent_core::provider::THREAD_MODEL));
        // With a key, its helper is left for the spawn to bind to the tab's key file: the
        // command line names no key, and is not started until it is bound.
        let keyed = Profile {
            command: "claude".into(),
            driver: None,
            ..on(ProviderKind::LiteLlm, Some("GW_KEY"))
        };
        let mut argv = startup_argv(
            Some(&with_provider_args(&keyed, Some("m")).unwrap()),
            Launch::Fresh,
        )
        .unwrap();
        assert!(agent_core::provider::needs_key_file(&argv));
        assert!(agent_core::provider::bind_key_file_args(
            &mut argv,
            "/run/u/k.key"
        ));
        assert!(!agent_core::provider::needs_key_file(&argv));
        let command = exec_command(Some(&argv));
        assert!(command[1].contains("cat -- "), "{command:?}");
        // A `--settings` of the profile's own is merged into it, or refuses the tab.
        let own = |value: &str| Profile {
            command: "claude".into(),
            driver: None,
            args: vec!["--settings".into(), value.into()],
            ..on(ProviderKind::Ollama, None)
        };
        let merged = with_provider_args(&own(r#"{"theme":"dark"}"#), Some("qwen3-coder")).unwrap();
        assert_eq!(merged.args.iter().filter(|a| *a == "--settings").count(), 1);
        assert!(
            merged.args[1].contains("\"theme\":\"dark\""),
            "{:?}",
            merged.args
        );
        assert!(with_provider_args(&own("/home/u/claude.json"), Some("qwen3-coder")).is_err());

        let (provider, driver) = terminal_provider(&Profile {
            command: "claude".into(),
            driver: None,
            ..on(ProviderKind::LiteLlm, Some("ANTHROPIC_API_KEY"))
        })
        .unwrap();
        assert_eq!(driver, agent_core::adapter::Driver::Claude);
        let mut env = vec![
            "HOME=/h".to_owned(),
            "ANTHROPIC_API_KEY=gateway-key".to_owned(),
            "CLAUDE_CODE_OAUTH_TOKEN=vendor".to_owned(),
            "ANTHROPIC_DEFAULT_HAIKU_MODEL=claude-haiku-from-the-shell".to_owned(),
        ];
        let (prelude, key) =
            apply_provider_env(&provider, driver, Some("qwen3-coder"), "/bin/zsh", &mut env)
                .unwrap();
        // The key is handed back for the tab's key file: neither the shell nor the CLI gets it.
        assert_eq!(key.as_deref(), Some("gateway-key"));
        assert!(!env.iter().any(|e| e.contains("gateway-key")), "{env:?}");
        // The values reach the shell under private names, copied into place after its rc ran.
        let private = |name: &str| format!("{PROVIDER_ENV_PREFIX}{name}");
        assert!(env.contains(&format!("{}=http://gw:4000", private("ANTHROPIC_BASE_URL"))));
        // Claude's own model names are the tab's model, the shell's value gone.
        assert!(env.contains(&format!(
            "{}=qwen3-coder",
            private("ANTHROPIC_DEFAULT_HAIKU_MODEL")
        )));
        assert!(!env
            .iter()
            .any(|e| e.contains("claude-haiku-from-the-shell")));
        assert!(!env
            .iter()
            .any(|e| e.starts_with("ANTHROPIC_API_KEY=")
                || e.starts_with("CLAUDE_CODE_OAUTH_TOKEN=")));
        // The prelude names no value, the key least of all: only builtins and variable names.
        assert!(!prelude.contains("gateway-key") && !prelude.contains("http://gw"));
        assert!(prelude.starts_with("unset "), "{prelude}");
        assert!(
            !prelude.contains("export AGENT_TERMINAL_PROVIDER_KEY"),
            "{prelude}"
        );
        assert!(prelude.ends_with("; "), "{prelude}");
        let mut unknown = vec!["ANTHROPIC_API_KEY=k".to_owned()];
        apply_provider_env(&provider, driver, None, "/bin/sh", &mut unknown).unwrap();
        assert!(!unknown
            .iter()
            .any(|e| e.contains(agent_core::provider::THREAD_MODEL)));
        // A shell whose syntax the prelude is not written in is refused.
        let mut fish = vec!["ANTHROPIC_API_KEY=k".to_owned()];
        let why =
            apply_provider_env(&provider, driver, None, "/usr/bin/fish", &mut fish).unwrap_err();
        assert!(why.contains("fish"), "{why}");
        // The key variable is not in the block: refused.
        let mut bare = vec!["HOME=/h".to_owned()];
        assert!(apply_provider_env(&provider, driver, None, "/bin/sh", &mut bare).is_err());
        assert!(with_provider_args(
            &Profile {
                provider: Some(ModelProvider {
                    base_url: Some("gw".into()),
                    ..ModelProvider::new(ProviderKind::Ollama)
                }),
                ..crate::config::new_agent_profile(agent_core::adapter::Driver::Claude)
            },
            Some("m")
        )
        .is_err());
        // A profile without a chat agent has nothing to run on a server.
        let shell = Profile {
            command: "bash".into(),
            driver: None,
            ..on(ProviderKind::Ollama, None)
        };
        assert_eq!(with_provider_args(&shell, None).unwrap(), shell);
    }

    #[test]
    fn a_terminal_tab_on_a_model_server_refuses_an_unreadable_env_file() {
        let vars = vec![("GW_KEY".to_owned(), "k".to_owned())];
        assert_eq!(terminal_env_file(Ok(vars.clone()), true), Ok(vars));
        let failed = || load_env_file_checked("/nonexistent/env.sh");
        let why = terminal_env_file(failed(), true).unwrap_err();
        assert!(why.contains("environment file"), "{why}");
        // Without a server the tab starts as before, without the file's variables.
        assert_eq!(terminal_env_file(failed(), false), Ok(Vec::new()));
    }

    /// A terminal tab's shell runs the user's rc before the command, and an rc may export the
    /// vendor's variables: the provider's are put back after it, right before the `exec`.
    #[test]
    fn a_terminal_tabs_rc_cannot_put_the_vendors_variables_back() {
        use agent_core::adapter::Driver;
        use agent_core::provider::{ModelProvider, ProviderKind};
        let home = tempfile::tempdir().unwrap();
        let rc = "export ANTHROPIC_API_KEY=vendor-key\n\
                  export ANTHROPIC_BASE_URL=https://vendor.example\n\
                  export ANTHROPIC_AUTH_TOKEN=vendor-token\n\
                  export ANTHROPIC_MODEL=opus\n";
        for file in [".bashrc", ".zshrc"] {
            std::fs::write(home.path().join(file), rc).unwrap();
        }
        let provider = ModelProvider {
            kind: ProviderKind::LiteLlm,
            base_url: Some("http://gw:4000".into()),
            api_key_env: Some("GW_KEY".into()),
        };
        let command = get_startup_command(Some(&profile("Env", "env")), Launch::Fresh);
        let mut ran = 0;
        for shell in [
            "/bin/sh",
            "/bin/bash",
            "/usr/bin/bash",
            "/bin/zsh",
            "/usr/bin/zsh",
        ] {
            if !std::path::Path::new(shell).exists() {
                continue;
            }
            let mut env = vec![
                format!("HOME={}", home.path().display()),
                format!("ZDOTDIR={}", home.path().display()),
                // sh -i reads $ENV.
                format!("ENV={}", home.path().join(".bashrc").display()),
                "PATH=/usr/bin:/bin".to_owned(),
                "GW_KEY=gateway-key".to_owned(),
            ];
            let (prelude, key) = apply_provider_env(
                &provider,
                Driver::Claude,
                Some("qwen3-coder"),
                shell,
                &mut env,
            )
            .unwrap();
            // The key is the tab's key file's, not the shell's.
            assert_eq!(key.as_deref(), Some("gateway-key"));
            let script = format!("{prelude}{}", command[1]);
            let out = std::process::Command::new(shell)
                .args([command[0].as_str(), script.as_str()])
                .env_clear()
                .envs(env.iter().filter_map(|e| e.split_once('=')))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            let seen = String::from_utf8_lossy(&out.stdout);
            let has = |line: &str| seen.lines().any(|l| l == line);
            assert!(has("ANTHROPIC_BASE_URL=http://gw:4000"), "{shell}: {seen}");
            // The key is nowhere in the CLI's environment, nor the variable it came from.
            assert!(!seen.contains("gateway-key"), "{shell}: {seen}");
            assert!(!seen.contains("GW_KEY="), "{shell}: {seen}");
            assert!(!seen.contains("ANTHROPIC_AUTH_TOKEN="), "{shell}: {seen}");
            assert!(has("ANTHROPIC_MODEL=qwen3-coder"), "{shell}: {seen}");
            assert!(!seen.contains("ANTHROPIC_API_KEY="), "{shell}: {seen}");
            assert!(!seen.contains("vendor"), "{shell}: {seen}");
            assert!(!seen.contains(PROVIDER_ENV_PREFIX), "{shell}: {seen}");
            // Nothing but the command's own output: the prelude writes nothing.
            assert!(seen.lines().all(|l| l.contains('=')), "{shell}: {seen}");
            ran += 1;
        }
        assert!(ran > 0, "no POSIX shell to run");

        // Codex is given its provider on the command line: nothing to put back, any shell.
        let mut env = vec!["GW_KEY=gateway-key".to_owned()];
        let prelude = apply_provider_env(
            &provider,
            Driver::Codex,
            Some("m"),
            "/usr/bin/fish",
            &mut env,
        );
        assert_eq!(prelude, Ok((String::new(), None)));
    }

    /// The new-thread folder table: the most specific folder that exists wins, and only an
    /// explicit one is refused when it is gone.
    #[test]
    fn a_new_threads_folder_follows_one_order() {
        use NewThreadDirSource as S;
        let exists = |d: &str| ["/x", "/p", "/c", "/a", "/s", "/h/proj"].contains(&d);
        let all = NewThreadDirs {
            explicit: Some("/x"),
            chosen_profile: Some("/p"),
            current: Some("/c"),
            agent_profile: Some("/a"),
            starting: "/s",
        };
        let pick = |dirs: NewThreadDirs<'_>| {
            resolve_new_thread_dir(&dirs, "/h", exists).map(|d| (d.dir, d.source, d.missing_start))
        };
        let ok = |dir: &str, source| Ok((dir.to_string(), source, None));
        assert_eq!(pick(all), ok("/x", S::Explicit));
        assert_eq!(
            pick(NewThreadDirs {
                explicit: None,
                ..all
            }),
            ok("/p", S::ChosenProfile)
        );
        assert_eq!(
            pick(NewThreadDirs {
                explicit: Some("  "),
                chosen_profile: None,
                ..all
            }),
            ok("/c", S::Current),
            "a blank folder is no folder"
        );
        assert_eq!(
            pick(NewThreadDirs {
                explicit: None,
                chosen_profile: Some("/gone"),
                current: None,
                ..all
            }),
            ok("/a", S::AgentProfile),
            "a missing profile folder is passed over"
        );
        assert_eq!(
            pick(NewThreadDirs {
                starting: "~/proj",
                ..NewThreadDirs::default()
            }),
            ok("/h/proj", S::Starting),
            "~ is expanded"
        );
        assert_eq!(
            pick(NewThreadDirs::default()),
            ok("/h", S::Home),
            "an unset starting directory is home, without a notice"
        );
        assert_eq!(
            pick(NewThreadDirs {
                current: Some("/removed-worktree"),
                starting: "/missing",
                ..NewThreadDirs::default()
            }),
            Ok(("/h".into(), S::Home, Some("/missing".into()))),
            "a missing starting directory falls back to home and says so"
        );
    }

    #[test]
    fn a_missing_explicit_folder_is_refused_not_replaced() {
        let dirs = NewThreadDirs {
            explicit: Some("~/gone"),
            current: Some("/c"),
            starting: "/s",
            ..NewThreadDirs::default()
        };
        assert_eq!(
            resolve_new_thread_dir(&dirs, "/h", |d| d != "/h/gone"),
            Err("/h/gone".to_string())
        );
    }

    /// [`super::read_indicator`] with the test process's own PATH: the real one would source
    /// the developer's shell rc.
    fn read_indicator(source: &crate::config::IndicatorSource) -> IndicatorState {
        read_indicator_with(source, &std::env::var("PATH").unwrap_or_default())
    }
    use tempfile::tempdir;

    fn profile(name: &str, command: &str) -> Profile {
        Profile {
            name: name.to_string(),
            command: command.to_string(),
            ..Profile::default()
        }
    }

    fn resumable(name: &str, command: &str) -> Profile {
        let mut p = profile(name, command);
        p.resume_args = Some(vec!["--resume".to_string(), "{id}".to_string()]);
        p
    }

    #[test]
    fn only_an_absolute_path_counts_as_the_shells_answer() {
        assert_eq!(
            shell_answer_path("/home/u/.nvm/bin/claude\n").as_deref(),
            Some("/home/u/.nvm/bin/claude")
        );
        // An rc banner comes first; the answer is the last line.
        assert_eq!(
            shell_answer_path("Welcome back\n/usr/bin/agy\n").as_deref(),
            Some("/usr/bin/agy")
        );
        // An alias is answered with its definition, a function with its bare name.
        assert_eq!(
            shell_answer_path("alias claude='npx claude --yolo'\n"),
            None
        );
        assert_eq!(shell_answer_path("claude='/opt/x/claude --flag'\n"), None);
        assert_eq!(shell_answer_path("claude\n"), None);
        assert_eq!(shell_answer_path("./claude\n"), None);
        assert_eq!(shell_answer_path(""), None);
        assert_eq!(shell_answer_path("\n"), None);
    }

    #[test]
    fn a_command_that_looks_like_an_option_is_never_looked_up() {
        let probe = SystemProbe::new(Some("/nonexistent".into()), None, Some("/bin/false".into()));
        assert_eq!(probe.locate("--help"), None);
        assert_eq!(probe.locate("-x"), None);
        assert_eq!(probe.locate(""), None);
    }

    #[test]
    fn resume_substitutes_the_id_after_the_profile_arguments() {
        let mut p = resumable("Claude", "claude");
        p.args = vec!["--model".to_string(), "opus".to_string()];
        assert_eq!(
            resume_argv(&p, "abc-123"),
            Some(vec![
                "claude".to_string(),
                "--model".to_string(),
                "opus".to_string(),
                "--resume".to_string(),
                "abc-123".to_string(),
            ])
        );
    }

    #[test]
    fn a_profile_without_resume_args_cannot_resume() {
        assert_eq!(resume_argv(&profile("Agy", "agy"), "abc"), None);
        let mut empty = profile("Claude", "claude");
        empty.resume_args = Some(Vec::new());
        assert_eq!(resume_argv(&empty, "abc"), None);
    }

    #[test]
    fn startup_command_resumes_when_asked() {
        let cmd = get_startup_command(
            Some(&resumable("Claude", "claude")),
            Launch::Resume("abc-123"),
        );
        assert_eq!(cmd[1], "exec 'claude' '--resume' 'abc-123'");
    }

    #[test]
    fn startup_command_ignores_resume_for_a_profile_that_cannot() {
        let cmd = get_startup_command(Some(&profile("Agy", "agy")), Launch::Resume("abc-123"));
        assert_eq!(cmd[1], "exec 'agy'");
    }

    fn handoff_capable(name: &str, command: &str) -> Profile {
        let mut p = resumable(name, command);
        p.session_id_args = Some(vec!["--session-id".to_string(), "{id}".to_string()]);
        p.prompt_args = Some(vec![
            "--prompt-interactive".to_string(),
            "{prompt}".to_string(),
        ]);
        p
    }

    #[test]
    fn a_new_session_pins_its_id_then_takes_its_prompt() {
        let launch = Launch::New {
            session_id: Some("abc-123"),
            prompt: Some("Read the brief"),
        };
        let cmd = get_startup_command(Some(&handoff_capable("Claude", "claude")), launch);
        assert_eq!(
            cmd[1],
            "exec 'claude' '--session-id' 'abc-123' '--prompt-interactive' 'Read the brief'"
        );
    }

    #[test]
    fn resume_wins_over_everything_a_new_session_would_add() {
        let cmd = get_startup_command(
            Some(&handoff_capable("Claude", "claude")),
            Launch::Resume("abc-123"),
        );
        assert_eq!(cmd[1], "exec 'claude' '--resume' 'abc-123'");
    }

    #[test]
    fn a_profile_without_the_templates_starts_plain() {
        let launch = Launch::New {
            session_id: Some("abc-123"),
            prompt: Some("Read the brief"),
        };
        let cmd = get_startup_command(Some(&profile("Gemini", "gemini")), launch);
        assert_eq!(cmd[1], "exec 'gemini'");
    }

    #[test]
    fn a_prompt_cannot_break_out_of_its_argument() {
        let launch = Launch::New {
            session_id: None,
            prompt: Some("it's $(reboot); `id` --dangerously-skip-permissions"),
        };
        let cmd = get_startup_command(Some(&handoff_capable("Claude", "claude")), launch);
        assert_eq!(
            cmd[1],
            r"exec 'claude' '--prompt-interactive' 'it'\''s $(reboot); `id` --dangerously-skip-permissions'"
        );
    }

    #[test]
    fn ages_read_naturally() {
        use std::time::Duration;
        assert_eq!(describe_age(Duration::from_secs(5)), "just now");
        assert_eq!(describe_age(Duration::from_secs(300)), "5 min ago");
        assert_eq!(describe_age(Duration::from_secs(2 * 3600)), "2 h ago");
        assert_eq!(describe_age(Duration::from_secs(30 * 3600)), "yesterday");
        assert_eq!(describe_age(Duration::from_secs(5 * 86400)), "5 days ago");
        assert_eq!(
            describe_age(Duration::from_secs(90 * 86400)),
            "3 months ago"
        );
    }

    #[test]
    fn paths_under_home_are_shortened() {
        assert_eq!(tildify("/home/u/git/x", "/home/u"), "~/git/x");
        assert_eq!(tildify("/home/u", "/home/u/"), "~");
        // A sibling that merely shares the prefix is not under home.
        assert_eq!(tildify("/home/user2/x", "/home/u"), "/home/user2/x");
        assert_eq!(tildify("/srv/x", ""), "/srv/x");
    }

    /// A stand-in for command lookup. The real probe spawns `which` and an
    /// interactive shell, which made the old tests depend on what happened to be
    /// installed on the machine running them.
    fn only<'a>(installed: &'a [&'a str]) -> impl FnMut(&str) -> bool + 'a {
        move |command| installed.contains(&command)
    }

    #[test]
    fn resolve_prefers_the_selected_profile() {
        let profiles = vec![profile("Claude", "claude"), profile("Gemini", "gemini")];
        let chosen = resolve_profile(&profiles, Some("Gemini"), only(&["claude", "gemini"]));
        assert_eq!(chosen.map(|p| p.name.as_str()), Some("Gemini"));
    }

    #[test]
    fn resolve_falls_back_when_the_selected_command_is_missing() {
        // Selecting a client you have not installed should still give you a
        // working terminal rather than the welcome screen.
        let profiles = vec![profile("Claude", "claude"), profile("Gemini", "gemini")];
        let chosen = resolve_profile(&profiles, Some("Gemini"), only(&["claude"]));
        assert_eq!(chosen.map(|p| p.name.as_str()), Some("Claude"));
    }

    #[test]
    fn resolve_falls_back_when_the_selected_profile_no_longer_exists() {
        let profiles = vec![profile("Claude", "claude")];
        let chosen = resolve_profile(&profiles, Some("Deleted"), only(&["claude"]));
        assert_eq!(chosen.map(|p| p.name.as_str()), Some("Claude"));
    }

    #[test]
    fn resolve_without_a_preference_takes_the_first_installed() {
        // List order is the preference order, as CliClient::Auto used to encode.
        let profiles = vec![
            profile("Claude", "claude"),
            profile("Agy", "agy"),
            profile("Gemini", "gemini"),
        ];
        let chosen = resolve_profile(&profiles, None, only(&["agy", "gemini"]));
        assert_eq!(chosen.map(|p| p.name.as_str()), Some("Agy"));
    }

    #[test]
    fn resolve_yields_nothing_when_no_command_is_installed() {
        let profiles = vec![profile("Claude", "claude")];
        assert!(resolve_profile(&profiles, None, only(&[])).is_none());
    }

    #[test]
    fn a_local_server_counts_as_a_way_to_work_but_only_after_every_command() {
        let local = |name: &str, disabled: bool| Profile {
            driver: Some(agent_core::adapter::Driver::Local),
            disabled,
            ..profile(name, "agent-terminal-local")
        };
        let profiles = vec![local("NAS", false), profile("Claude", "claude")];
        let chosen = resolve_profile(&profiles, None, only(&["claude"]));
        assert_eq!(chosen.map(|p| p.name.as_str()), Some("Claude"));
        let chosen = resolve_profile(&profiles, None, only(&[]));
        assert_eq!(chosen.map(|p| p.name.as_str()), Some("NAS"));
        let off = vec![local("NAS", true)];
        assert!(resolve_profile(&off, None, only(&[])).is_none());
    }

    #[test]
    fn startup_command_execs_the_profile_command() {
        // exec so the CLI owns the TTY; without it the CLI runs as a child job
        // and comes up degraded.
        let cmd = get_startup_command(Some(&profile("Claude", "claude")), Launch::Fresh);
        assert_eq!(cmd[0], "-ic");
        assert_eq!(cmd[1], "exec 'claude'");
    }

    #[test]
    fn startup_command_includes_profile_arguments() {
        let mut p = profile("Claude", "claude");
        p.args = vec!["--model".to_string(), "opus".to_string()];
        assert_eq!(
            get_startup_command(Some(&p), Launch::Fresh)[1],
            "exec 'claude' '--model' 'opus'"
        );
    }

    #[test]
    fn startup_command_quotes_arguments_against_the_wrapping_shell() {
        // The command string is handed to `$SHELL -ic`, so an unquoted argument
        // with a space would be re-split and one with a $ would be expanded.
        let mut p = profile("Claude", "claude");
        p.args = vec!["a b".to_string(), "$HOME".to_string(), "it's".to_string()];
        let rendered = get_startup_command(Some(&p), Launch::Fresh)[1].clone();
        assert!(rendered.contains("'a b'"), "{rendered}");
        assert!(rendered.contains("'$HOME'"), "{rendered}");
        assert!(rendered.contains(r"'it'\''s'"), "{rendered}");
    }

    #[test]
    fn startup_command_without_a_profile_falls_back_to_the_shell() {
        let cmd = get_startup_command(None, Launch::Fresh);
        assert_eq!(cmd[0], "-ic");
        assert_eq!(cmd[1], "exec \"$0\"");
    }

    /// The shell execs itself, whatever `$SHELL` says: with it unset (a container, a service),
    /// `exec $SHELL` was a bare `exec`, so the shell exited at once and a thread's drawer closed.
    #[test]
    fn startup_command_without_a_profile_runs_without_shell_set() {
        use std::os::unix::process::CommandExt;
        if !std::path::Path::new("/bin/sh").exists() || !std::path::Path::new("/bin/echo").exists()
        {
            return;
        }
        let cmd = get_startup_command(None, Launch::Fresh);
        // The spawned shell is its own argv[0]; /bin/echo stands in for it so the exec shows.
        let out = std::process::Command::new("/bin/sh")
            .arg0("/bin/echo")
            .args(["-c", &cmd[1]])
            .env_remove("SHELL")
            .output()
            .expect("run /bin/sh");
        assert!(out.status.success());
        assert_eq!(out.stdout, b"\n", "the shell did not exec itself");
    }

    #[test]
    fn command_cache_records_negatives_as_well_as_hits() {
        // A negative is the expensive case worth remembering: it costs a `which`,
        // five path checks and an interactive shell to establish.
        clear_command_cache();
        assert_eq!(cached_command_available("claude"), None);
        cache_command_available("claude", false);
        assert_eq!(cached_command_available("claude"), Some(false));
        cache_command_available("agy", true);
        assert_eq!(cached_command_available("agy"), Some(true));
        assert_eq!(cached_command_available("claude"), Some(false));
        clear_command_cache();
        assert_eq!(cached_command_available("agy"), None);
    }

    #[test]
    fn env_file_contributes_exported_variables() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("env.sh");
        // No `export` on the second one: `set -a` must still pick it up.
        std::fs::write(&path, "export FOO=bar\nBAZ=qux\n").unwrap();

        let env = load_env_file_checked(path.to_str().unwrap()).unwrap_or_default();
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("FOO"), Some("bar"));
        assert_eq!(get("BAZ"), Some("qux"));
    }

    #[test]
    fn a_missing_env_file_is_reported_rather_than_fatal() {
        assert!(load_env_file_checked("/nonexistent/env.sh").is_err());
        assert!(load_env_file_for_profile("/nonexistent/env.sh", &["X".into()]).is_err());
    }

    #[test]
    fn env_file_returns_only_what_it_changed() {
        // `env` prints the whole environment, nearly all of it inherited. Passing
        // that through would append ~100 redundant entries per session and name
        // every variable the user has set — secrets included — in the logs.
        let dir = tempdir().unwrap();
        let path = dir.path().join("env.sh");
        std::fs::write(&path, "export AGENT_TERMINAL_TEST_ONLY=yes\n").unwrap();

        let env = load_env_file_checked(path.to_str().unwrap()).unwrap_or_default();
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();

        assert!(keys.contains(&"AGENT_TERMINAL_TEST_ONLY"));
        // PATH and HOME are inherited unchanged, so they must not come back.
        assert!(
            !keys.contains(&"PATH"),
            "inherited PATH leaked through: {keys:?}"
        );
        assert!(
            !keys.contains(&"HOME"),
            "inherited HOME leaked through: {keys:?}"
        );
        assert!(!keys.contains(&"SHLVL"), "shell bookkeeping leaked through");
    }

    #[test]
    fn env_file_can_override_an_inherited_value() {
        // Overriding is the point of the feature, so a variable that exists but
        // differs must still come through.
        let dir = tempdir().unwrap();
        let path = dir.path().join("env.sh");
        std::fs::write(&path, "export TERM=dumb-for-test\n").unwrap();

        let env = load_env_file_checked(path.to_str().unwrap()).unwrap_or_default();
        assert_eq!(
            env.iter()
                .find(|(k, _)| k == "TERM")
                .map(|(_, v)| v.as_str()),
            Some("dumb-for-test")
        );
    }

    #[test]
    fn env_file_export_equal_to_inherited_is_kept_for_a_cleared_key() {
        // The session strips `clear_env` keys from the inherited block, then applies the file.
        // A file that re-exports the inherited value of such a key must keep it.
        let dir = tempdir().unwrap();
        let path = dir.path().join("env.sh");
        // The inherited value is written literally: the shell unsets cleared keys first.
        let home = std::env::var("HOME").unwrap();
        std::fs::write(&path, format!("export HOME='{home}'\n")).unwrap();
        let empty = dir.path().join("empty.sh");
        std::fs::write(&empty, "").unwrap();
        let path = path.to_str().unwrap();

        // A file that exports nothing restores nothing, whatever the patterns clear.
        for pattern in ["HOME", "HO*"] {
            let none =
                load_env_file_for_profile(empty.to_str().unwrap(), &[pattern.to_string()]).unwrap();
            assert!(none.is_empty(), "pattern {pattern}: {none:?}");
        }

        let plain = load_env_file_for_profile(path, &[]).unwrap();
        assert!(plain.iter().all(|(k, _)| k != "HOME"), "unchanged: dropped");

        for pattern in ["HOME", "HO*"] {
            let kept = load_env_file_for_profile(path, &[pattern.to_string()]).unwrap();
            assert!(
                kept.iter().any(|(k, _)| k == "HOME"),
                "pattern {pattern} must keep the export: {kept:?}"
            );
        }
        let other = load_env_file_for_profile(path, &["OTHER".to_string()]).unwrap();
        assert!(other.iter().all(|(k, _)| k != "HOME"));
    }

    #[test]
    fn env_file_survives_a_non_unicode_inherited_variable() {
        use std::os::unix::ffi::OsStrExt;
        // Runs in a child process so the test process's own environment is untouched.
        if std::env::var_os("AT_TEST_NON_UNICODE_CHILD").is_some() {
            let dir = tempdir().unwrap();
            let path = dir.path().join("env.sh");
            std::fs::write(&path, "export AT_TEST_ADDED=1\n").unwrap();
            let env = load_env_file_checked(path.to_str().unwrap()).unwrap();
            assert!(env.iter().any(|(k, _)| k == "AT_TEST_ADDED"));
            // The invalid value was inherited and untouched: not returned, not altered.
            assert!(
                env.iter().all(|(k, _)| k != "AT_TEST_BAD_BYTES"),
                "inherited non-UTF-8 value came back: {env:?}"
            );
            // A value the file itself sets that is not UTF-8 is dropped, never altered.
            let bad = dir.path().join("bad.sh");
            std::fs::write(&bad, "export AT_TEST_FILE_BAD=\"$(printf 'a\\351')\"\n").unwrap();
            let env = load_env_file_checked(bad.to_str().unwrap()).unwrap();
            assert!(env.iter().all(|(k, _)| k != "AT_TEST_FILE_BAD"), "{env:?}");
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "utils::tests::env_file_survives_a_non_unicode_inherited_variable",
                "--test-threads=1",
            ])
            .env("AT_TEST_NON_UNICODE_CHILD", "1")
            .env(
                "AT_TEST_BAD_BYTES",
                std::ffi::OsStr::from_bytes(b"caf\xe9\xff"),
            )
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child panicked: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn locate_refuses_a_directory_and_a_non_executable_candidate() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let probe = SystemProbe::new(
            Some("/nonexistent-agent-terminal-path".into()),
            Some(home.path().to_str().unwrap().into()),
            Some("/bin/sh".into()),
        );

        std::fs::create_dir(bin.join("at-test-dir-cmd")).unwrap();
        assert_eq!(probe.locate("at-test-dir-cmd"), None, "a directory");

        let plain = bin.join("at-test-plain-cmd");
        std::fs::write(&plain, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(probe.locate("at-test-plain-cmd"), None, "no execute bit");

        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            probe.locate("at-test-plain-cmd"),
            Some(plain.to_str().unwrap().to_string())
        );
    }

    #[test]
    fn strip_env_removes_the_parent_session_markers() {
        // The bug: a terminal launched from inside an agent session passed that
        // session's identity to the CLI it spawned, which then treated itself as
        // a nested child and turned off transcript saving.
        let mut env = vec![
            "PATH=/usr/bin".to_string(),
            "CLAUDE_CODE_CHILD_SESSION=1".to_string(),
            "CLAUDECODE=1".to_string(),
            "CLAUDE_CODE_SESSION_ID=abc123".to_string(),
            "HOME=/home/someone".to_string(),
        ];
        let removed = strip_env(&mut env, &crate::config::default_clear_env());

        assert!(env.contains(&"PATH=/usr/bin".to_string()));
        assert!(env.contains(&"HOME=/home/someone".to_string()));
        assert!(!env.iter().any(|e| e.starts_with("CLAUDE")));
        assert!(removed.contains(&"CLAUDE_CODE_CHILD_SESSION".to_string()));
        assert_eq!(removed.len(), 3);
    }

    #[test]
    fn strip_env_leaves_settings_that_share_the_prefix() {
        // Why the default list is specific rather than a CLAUDE_CODE_* sweep:
        // authentication, provider selection and user preferences share that
        // prefix, and silently dropping them would break a working setup.
        let mut env = vec![
            "CLAUDE_CODE_OAUTH_TOKEN=secret".to_string(),
            "CLAUDE_CODE_USE_BEDROCK=1".to_string(),
            "CLAUDE_CODE_ENABLE_TELEMETRY=1".to_string(),
            "CLAUDE_CONFIG_DIR=/home/someone/.claude".to_string(),
        ];
        let removed = strip_env(&mut env, &crate::config::default_clear_env());

        assert!(removed.is_empty(), "unexpectedly removed {removed:?}");
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn strip_env_supports_a_trailing_wildcard() {
        let mut env = vec![
            "MYAPP_SESSION=1".to_string(),
            "MYAPP_TOKEN=x".to_string(),
            "MYAPPLE=keep".to_string(),
            "OTHER=keep".to_string(),
        ];
        let removed = strip_env(&mut env, &["MYAPP_*".to_string()]);

        assert_eq!(removed.len(), 2);
        assert!(env.contains(&"OTHER=keep".to_string()));
        // The underscore is part of the prefix, so MYAPPLE is untouched.
        assert!(env.contains(&"MYAPPLE=keep".to_string()));
    }

    #[test]
    fn strip_env_with_no_patterns_changes_nothing() {
        let mut env = vec!["A=1".to_string(), "B=2".to_string()];
        assert!(strip_env(&mut env, &[]).is_empty());
        assert_eq!(env.len(), 2);
    }

    #[test]
    fn strip_env_leaves_malformed_entries_alone() {
        // An entry with no '=' is not ours to interpret.
        let mut env = vec!["NOT_AN_ASSIGNMENT".to_string(), "A=1".to_string()];
        strip_env(&mut env, &["NOT_AN_ASSIGNMENT".to_string()]);
        assert_eq!(env.len(), 2);
    }

    #[test]
    fn an_indicator_file_path_may_use_a_tilde() {
        let home = std::env::var("HOME").unwrap();
        let state = read_indicator(&crate::config::IndicatorSource::File {
            path: "~/definitely-not-a-real-report-xyz.txt".to_string(),
        });
        match state {
            // The reported path proves the tilde was expanded before the read.
            IndicatorState::Unknown { reason } => assert!(reason.contains(&home), "{reason}"),
            other => panic!("expected unknown, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_indicator_file_is_unknown_not_ok() {
        // The bug this whole feature exists to prevent: the predecessor read a
        // path that no longer existed, treated the failure as "no drift", and
        // rendered a green shield for a system it had never checked.
        let state = read_indicator(&crate::config::IndicatorSource::File {
            path: "/nonexistent/drift_report.txt".to_string(),
        });
        assert!(
            matches!(state, IndicatorState::Unknown { .. }),
            "an unreadable source must not read as healthy, got {state:?}"
        );
    }

    #[test]
    fn an_empty_indicator_file_is_ok_and_a_populated_one_warns() {
        let dir = tempdir().unwrap();

        let empty = dir.path().join("empty.txt");
        std::fs::write(&empty, "\n   \n").unwrap();
        assert_eq!(
            read_indicator(&crate::config::IndicatorSource::File {
                path: empty.to_string_lossy().to_string(),
            }),
            IndicatorState::Ok {
                detail: String::new()
            }
        );

        let populated = dir.path().join("drift.txt");
        std::fs::write(&populated, "role x drifted\n").unwrap();
        let state = read_indicator(&crate::config::IndicatorSource::File {
            path: populated.to_string_lossy().to_string(),
        });
        match state {
            IndicatorState::Warn { detail } => assert!(detail.contains("role x drifted")),
            other => panic!("expected a warning, got {other:?}"),
        }
    }

    #[test]
    fn the_shell_path_is_the_last_marked_line_whatever_the_rc_printed() {
        let out = "Welcome!\nagent-terminal-path=/fake\n\nagent-terminal-path=/home/u/.local/bin:/usr/bin\n";
        assert_eq!(
            parse_shell_path(out).as_deref(),
            Some("/home/u/.local/bin:/usr/bin")
        );
        assert_eq!(parse_shell_path("no marker here\n"), None);
        assert_eq!(parse_shell_path("agent-terminal-path=\n"), None);
    }

    #[test]
    fn a_missing_indicator_command_is_found_or_explained() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("my-probe");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        let search = dir.path().display().to_string();
        // Not executable yet: spawning it would fail, so it does not count.
        assert!(!command_exists("my-probe", &search));
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(command_exists("my-probe", &search));
        assert!(command_exists(&tool.display().to_string(), ""));
        assert!(!command_exists("my-probe", "/nonexistent"));
        assert!(!command_exists("/nonexistent/my-probe", &search));

        // Unknown, with the steps to set it up, never a bare "os error 2".
        let state = read_indicator(&crate::config::IndicatorSource::Command {
            argv: vec!["agent-terminal-no-such-probe".to_string()],
            timeout_secs: 5,
        });
        let IndicatorState::Unknown { reason } = state else {
            panic!("a missing command is unknown, not {state:?}");
        };
        assert!(reason.contains("not installed"), "{reason}");
        assert!(
            reason.contains("command -v agent-terminal-no-such-probe"),
            "{reason}"
        );
        assert!(reason.contains("config.json"), "{reason}");
    }

    #[test]
    fn indicator_command_exit_status_selects_the_state() {
        assert_eq!(
            read_indicator(&crate::config::IndicatorSource::Command {
                argv: vec!["true".to_string()],
                timeout_secs: 5,
            }),
            IndicatorState::Ok {
                detail: String::new()
            }
        );

        let state = read_indicator(&crate::config::IndicatorSource::Command {
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo 'LiteLLM: 100 tok'; exit 0".to_string(),
            ],
            timeout_secs: 5,
        });
        assert_eq!(
            state,
            IndicatorState::Ok {
                detail: "LiteLLM: 100 tok".to_string()
            }
        );

        let state = read_indicator(&crate::config::IndicatorSource::Command {
            argv: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo bad; exit 1".to_string(),
            ],
            timeout_secs: 5,
        });
        match state {
            IndicatorState::Warn { detail } => assert!(detail.contains("bad")),
            other => panic!("expected a warning, got {other:?}"),
        }
    }

    #[test]
    fn an_unrunnable_indicator_command_is_unknown() {
        let state = read_indicator(&crate::config::IndicatorSource::Command {
            argv: vec!["definitely-not-a-real-command-xyz".to_string()],
            timeout_secs: 5,
        });
        assert!(matches!(state, IndicatorState::Unknown { .. }), "{state:?}");
    }

    #[test]
    fn an_empty_indicator_command_is_unknown() {
        let state = read_indicator(&crate::config::IndicatorSource::Command {
            argv: Vec::new(),
            timeout_secs: 5,
        });
        assert!(matches!(state, IndicatorState::Unknown { .. }), "{state:?}");
    }

    #[test]
    fn a_hanging_indicator_command_times_out() {
        // A configured command is arbitrary; without a bound it would hold a
        // worker thread for the life of the process.
        let state = read_indicator(&crate::config::IndicatorSource::Command {
            argv: vec!["sleep".to_string(), "30".to_string()],
            timeout_secs: 1,
        });
        match state {
            IndicatorState::Unknown { reason } => assert!(reason.contains("did not finish")),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[test]
    fn a_background_job_holding_the_pipes_does_not_outlast_the_timeout() {
        // What an rc's `foo &` does to a probe: the shell exits, the job keeps
        // its stdout. The call must come back, with what was printed, shortly
        // after the exit — not at the (here generous) overall timeout.
        let started = std::time::Instant::now();
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo found; sleep 30 &"]);
        let output = run_command(cmd, "sh", 10).expect("the command itself finished");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "found");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "waited on the background job: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn test_resolve_working_directory() {
        let dir = tempdir().unwrap();
        let home_dir = dir.path().to_str().unwrap().to_string();

        // Empty and whitespace-only both mean "use home".
        assert_eq!(resolve_working_directory("", &home_dir), home_dir);
        assert_eq!(resolve_working_directory("  ", &home_dir), home_dir);

        // A path that does not exist falls back rather than failing to spawn.
        assert_eq!(
            resolve_working_directory("/non/existent/path", &home_dir),
            home_dir
        );

        assert_eq!(resolve_working_directory("~", &home_dir), home_dir);

        let sub_dir = dir.path().join("projects");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let sub_dir_str = sub_dir.to_str().unwrap();

        assert_eq!(
            resolve_working_directory(sub_dir_str, &home_dir),
            sub_dir_str
        );
        assert_eq!(
            resolve_working_directory("~/projects", &home_dir),
            sub_dir_str
        );

        // A file is not somewhere a session can start.
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(
            resolve_working_directory(file.to_str().unwrap(), &home_dir),
            home_dir
        );

        // `~user` is someone else's home: not spliced onto ours.
        assert_eq!(expand_tilde_with("~projects", &home_dir), "~projects");
    }
}
