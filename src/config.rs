pub use agent_kit::difftool::DiffTool;
pub use agent_kit::editor::EditorTool;
pub use agent_kit::merge::MergeMethod;
pub use agent_kit::sessions::SessionFormat;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "lowercase")]
pub enum CliClient {
    #[default]
    Auto,
    Gemini,
    Agy,
    Claude,
}

impl std::fmt::Display for CliClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliClient::Auto => write!(f, "Auto-detect"),
            CliClient::Gemini => write!(f, "Gemini"),
            CliClient::Agy => write!(f, "Antigravity"),
            CliClient::Claude => write!(f, "Claude"),
        }
    }
}

impl CliClient {
    pub const ALL: [CliClient; 4] = [
        CliClient::Auto,
        CliClient::Gemini,
        CliClient::Agy,
        CliClient::Claude,
    ];
}

/// A launchable session: a name, the command to run, and where to run it.
///
/// This replaces the closed `CliClient` enum. Adding a fourth CLI used to mean
/// editing the enum, its `Display`, four arms of the detection function and two
/// hand-maintained index↔variant mappings in the settings dialog; it is now a
/// `config.json` edit with no recompile.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    #[serde(default)]
    pub local: agent_core::local_context::LocalProfileOptions,
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub resume_args: Option<Vec<String>>,
    #[serde(default)]
    pub session_store: Option<String>,
    #[serde(default)]
    pub session_title: Option<String>,
    #[serde(default)]
    pub session_format: SessionFormat,
    #[serde(default)]
    pub session_id_args: Option<Vec<String>>,
    #[serde(default)]
    pub prompt_args: Option<Vec<String>>,
    #[serde(default)]
    pub limit_markers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<agent_core::adapter::Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub available_for_delegation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<agent_core::adapter::Driver>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<agent_core::provider::ModelProvider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_to_run: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headroom_probe: Option<agent_core::headroom_probe::HeadroomProbe>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_mcp_servers: Vec<agent_core::delegation::launch::ChildMcpServer>,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub share_mcp_with_workers: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            local: Default::default(),
            id: new_profile_id(),
            name: String::new(),
            command: String::new(),
            args: Vec::new(),
            dir: None,
            env_file: None,
            resume_args: None,
            session_store: None,
            session_title: None,
            session_format: SessionFormat::default(),
            session_id_args: None,
            prompt_args: None,
            limit_markers: None,
            default_model: None,
            default_mode: None,
            default_effort: None,
            disabled: false,
            available_for_delegation: false,
            driver: None,
            provider: None,
            free_to_run: None,
            headroom_probe: None,
            child_mcp_servers: Vec::new(),
            share_mcp_with_workers: true,
        }
    }
}

/// Whether `id` has the profile-id shape: `^[a-z0-9-]{1,64}$`.
pub fn is_valid_profile_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A fresh profile id: `p-` and 16 lowercase hex characters.
///
/// Only uniqueness matters, not secrecy: an id names a profile in the config and is never a
/// credential. The bits come from `RandomState` (randomly keyed per process by the OS), mixed
/// with the clock, the process id and a counter, so two ids made in one nanosecond still
/// differ. The app has no RNG dependency and this adds none.
pub fn new_profile_id() -> String {
    format!("p-{}", fresh_hex())
}

/// A fresh saved prompt id: `s-` and 16 lowercase hex characters, made as [`new_profile_id`].
pub fn new_saved_prompt_id() -> String {
    format!("s-{}", fresh_hex())
}

fn fresh_hex() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.write_u32(std::process::id());
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    format!("{:016x}", hasher.finish())
}

/// The chat driver a profile's command runs, judged by the command's file
/// name: `claude`, `agy` or `codex`, wherever it is installed. A file name that
/// names no agent falls back to the agent the profile records ([`Profile::driver`]),
/// so `claude-nightly` set in Preferences → Agents stays Claude's. Anything else
/// (Gemini, a hand-written wrapper script) has no adapter and runs as a Terminal
/// thread only. A file name that names another agent wins over the record, so a
/// hand edit to another CLI never runs it under the wrong adapter.
pub fn profile_driver(profile: &Profile) -> Option<agent_core::adapter::Driver> {
    command_driver(&profile.command).or(profile.driver)
}

/// The driver whose default command is `command`'s file name.
fn command_driver(command: &str) -> Option<agent_core::adapter::Driver> {
    use agent_core::adapter::Driver;
    let name = Path::new(command.trim())
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())?;
    Driver::ALL
        .into_iter()
        .find(|d| d.info().default_command == name)
}

/// A fresh profile for `driver`'s chat agent, with the known CLI settings filled in. Used when
/// Preferences → Agents edits an agent the profile list has no entry for.
pub fn new_agent_profile(driver: agent_core::adapter::Driver) -> Profile {
    let info = driver.info();
    let mut profile = Profile {
        name: info.profile_name.to_string(),
        command: info.default_command.to_string(),
        driver: Some(driver),
        ..Profile::default()
    };
    if agent_core::provider::required(driver) {
        profile.disabled = true;
        profile.provider = Some(agent_core::provider::ModelProvider::new(
            agent_core::provider::ProviderKind::Ollama,
        ));
    }
    apply_known_settings(&mut profile);
    profile
}

/// `base`, or `base 2`, `base 3`… : the first that no profile in `profiles` is named.
pub fn unique_profile_name(profiles: &[Profile], base: &str) -> String {
    let taken = |name: &str| profiles.iter().any(|p| p.name == name);
    if !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base} {n}"))
        .find(|name| !taken(name))
        .unwrap_or_else(|| base.to_owned())
}

/// Why `name` cannot name the profile `id`: empty, or another profile's.
pub fn profile_name_problem(profiles: &[Profile], id: &str, name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return Some("A name is required".to_owned());
    }
    profiles
        .iter()
        .any(|p| p.id != id && p.name == name)
        .then(|| format!("Another profile is already named “{name}”"))
}

/// The model server `profile` runs on: its own, or for an agent that must have one
/// ([`agent_core::provider::required`]) the default server on this machine.
pub fn profile_provider(
    profile: &Profile,
    driver: agent_core::adapter::Driver,
) -> Option<agent_core::provider::ModelProvider> {
    profile.provider.clone().or_else(|| {
        agent_core::provider::required(driver).then(|| {
            agent_core::provider::ModelProvider::new(agent_core::provider::ProviderKind::Ollama)
        })
    })
}

/// Whether `profile`'s models cost nothing per token: its own say ([`Profile::free_to_run`]),
/// else its server's kind. A profile with no server runs its vendor's models, which are metered.
pub fn profile_is_free(profile: &Profile, driver: agent_core::adapter::Driver) -> bool {
    profile_provider(profile, driver).is_some_and(|server| {
        profile
            .free_to_run
            .unwrap_or_else(|| server.kind.free_by_default())
    })
}

/// What to store in [`Profile::free_to_run`] when the user picks `on`: nothing when that is what
/// the server's kind already says, so the switch keeps following the kind.
pub fn free_to_run_choice(
    profile: &Profile,
    driver: agent_core::adapter::Driver,
    on: bool,
) -> Option<bool> {
    let default = profile_provider(profile, driver).is_some_and(|s| s.kind.free_by_default());
    (on != default).then_some(on)
}

/// Picks the agent for a new chat thread.
///
/// In order: the explicit "default agent" choice, the default profile's agent
/// (when it has a chat driver), then every driver in registry order. Only an agent
/// `usable` accepts (detected and enabled: see `availability`) is picked; `None` when
/// none is.
pub fn choose_default_agent(
    explicit: Option<agent_core::adapter::Driver>,
    default_profile: Option<agent_core::adapter::Driver>,
    usable: impl Fn(agent_core::adapter::Driver) -> bool,
) -> Option<agent_core::adapter::Driver> {
    [explicit, default_profile]
        .into_iter()
        .flatten()
        .chain(agent_core::adapter::Driver::ALL)
        .find(|d| usable(*d))
}

/// The model configured in `driver`'s own settings file (`settings.json`, `config.toml`).
pub fn agent_settings_model(
    driver: agent_core::adapter::Driver,
    home: Option<&Path>,
) -> Option<String> {
    let home_buf = if cfg!(test) {
        home.map(PathBuf::from)
    } else {
        home.map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
    };
    let home = home_buf.as_deref()?;
    match driver {
        agent_core::adapter::Driver::Claude => claude_settings_model(home),
        agent_core::adapter::Driver::Agy => agy_settings_model(home),
        agent_core::adapter::Driver::Codex => codex_settings_model(home),
        agent_core::adapter::Driver::Local => None,
    }
}

/// The model configured in the settings file of the agent running `command`.
pub fn agent_settings_model_for_command(command: &str, home: Option<&Path>) -> Option<String> {
    agent_settings_model(command_driver(command)?, home)
}

fn claude_settings_model(home: &Path) -> Option<String> {
    let settings_path = home.join(".claude/settings.json");
    let content = std::fs::read_to_string(settings_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&content).ok()?;
    val.get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn agy_settings_model(home: &Path) -> Option<String> {
    let cli_path = home.join(".gemini/antigravity-cli/settings.json");
    let gemini_path = home.join(".gemini/settings.json");
    let content = std::fs::read_to_string(&cli_path)
        .or_else(|_| std::fs::read_to_string(&gemini_path))
        .ok()?;
    let val: serde_json::Value = serde_json::from_str(&content).ok()?;
    let raw = val.get("model")?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(normalize_agy_model_setting(raw))
}

fn normalize_agy_model_setting(model: &str) -> String {
    let trimmed = model.trim();
    if let Some(open) = trimmed.rfind('(') {
        if let Some(close) = trimmed[open..].find(')') {
            let effort = trimmed[open + 1..open + close].trim().to_lowercase();
            let base_display = trimmed[..open].trim();
            let base_slug = base_display.to_lowercase().replace(' ', "-");
            return format!("{base_slug}-{effort}");
        }
    }
    if trimmed.contains(' ') {
        trimmed.to_lowercase().replace(' ', "-")
    } else {
        trimmed.to_string()
    }
}

fn codex_settings_model(home: &Path) -> Option<String> {
    let config_path = home.join(".codex/config.toml");
    if let Ok(content) = std::fs::read_to_string(&config_path) {
        if let Some(model) = parse_toml_top_level_model(&content) {
            return Some(model);
        }
    }
    let cache_path = home.join(".codex/models_cache.json");
    if let Ok(content) = std::fs::read_to_string(&cache_path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(models) = val.get("models").and_then(serde_json::Value::as_array) {
                if let Some(first) = models.first() {
                    if let Some(slug) = first.get("slug").and_then(serde_json::Value::as_str) {
                        let trimmed = slug.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn parse_toml_top_level_model(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == "model" {
                let v = v.trim();
                let stripped = v.trim_matches(|c| c == '"' || c == '\'');
                if !stripped.is_empty() {
                    return Some(stripped.to_string());
                }
            }
        }
    }
    None
}

impl Profile {
    /// A copy of this profile with a new id and `name`, for "duplicate". The copy must never
    /// share the original's id, or the two would be one profile to anything that refers to ids.
    pub fn duplicate(&self, name: impl Into<String>) -> Profile {
        Profile {
            id: new_profile_id(),
            name: name.into(),
            ..self.clone()
        }
    }

    /// The full argv to exec, command first.
    pub fn argv(&self) -> Vec<String> {
        let mut argv = Vec::with_capacity(1 + self.args.len());
        argv.push(self.command.clone());
        argv.extend(self.args.iter().cloned());
        argv
    }

    /// Whether this profile knows how to resume a session.
    pub fn can_resume(&self) -> bool {
        self.resume_args.as_ref().is_some_and(|a| !a.is_empty())
    }

    /// Whether this profile can start a session under a chosen ID.
    pub fn can_pin_session_id(&self) -> bool {
        self.session_id_args.as_ref().is_some_and(|a| !a.is_empty())
    }

    /// Whether this profile can start with an initial prompt, and so take a
    /// hand-off.
    pub fn can_take_prompt(&self) -> bool {
        self.prompt_args.as_ref().is_some_and(|a| !a.is_empty())
    }

    /// The default model configured for this profile: either explicitly chosen on the profile,
    /// or pulled from the agent's settings file when left on the CLI's default.
    pub fn effective_default_model(&self, home: Option<&Path>) -> Option<String> {
        self.default_model
            .clone()
            .or_else(|| agent_settings_model_for_command(&self.command, home))
    }
}

/// Settings for a CLI whose conventions are known.
struct KnownProfile {
    resume_args: Vec<String>,
    store: String,
    title: Option<String>,
    format: SessionFormat,
    session_id_args: Option<Vec<String>>,
    prompt_args: Vec<String>,
    limit_markers: Option<Vec<String>>,
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

/// The settings for CLIs whose conventions are known, keyed by command.
///
/// Claude: `--resume`/`--session-id`, the `~/.claude/projects/<dir>/<id>.jsonl`
/// layout and `aiTitle` records were checked against the installed CLI and its
/// transcripts; its quota signal is structured, so it needs no markers.
///
/// Agy: `--conversation <id>` and `--prompt-interactive` were read from the
/// binary's own flag text, and `history.jsonl` from a real log. Whether
/// `--conversation` accepts an ID it has never seen is unknown, so it gets no
/// `session_id_args`. Its quota message has not been captured yet; the markers
/// are the Google API's error names.
///
/// Another CLI gets these by declaring the fields in config, not by an entry here.
fn known_profile_settings(command: &str) -> Option<KnownProfile> {
    match command {
        "claude" => Some(KnownProfile {
            resume_args: strings(&["--resume", "{id}"]),
            store: "~/.claude/projects".to_string(),
            title: Some("/aiTitle".to_string()),
            format: SessionFormat::Jsonl,
            session_id_args: Some(strings(&["--session-id", "{id}"])),
            prompt_args: strings(&["{prompt}"]),
            limit_markers: None,
        }),
        "agy" => Some(KnownProfile {
            resume_args: strings(&["--conversation", "{id}"]),
            store: "~/.gemini/antigravity-cli/history.jsonl".to_string(),
            title: None,
            format: SessionFormat::AgyHistory,
            session_id_args: None,
            prompt_args: strings(&["--prompt-interactive", "{prompt}"]),
            limit_markers: Some(strings(&["RESOURCE_EXHAUSTED", "quota exceeded"])),
        }),
        "codex" => Some(KnownProfile {
            resume_args: strings(&["app-server"]),
            store: "~/.codex/sessions".to_string(),
            title: None,
            format: SessionFormat::Jsonl,
            session_id_args: None,
            prompt_args: strings(&["{prompt}"]),
            limit_markers: None,
        }),
        _ => None,
    }
}

/// Fills in whatever a known CLI's profile has not set.
///
/// Only an absent field is filled: an explicit empty list (`"resume_args": []`)
/// is an opt-out and stays one. Resume and store go together, because a store
/// without the arguments, or the reverse, is a half-configured profile the user
/// chose. The title pointer and format follow the store only when it is the
/// known one — a custom store's layout is not ours to guess.
fn apply_known_settings(profile: &mut Profile) {
    let Some(known) = known_profile_settings(&profile.command) else {
        return;
    };
    if profile.resume_args.is_none() && profile.session_store.is_none() {
        profile.resume_args = Some(known.resume_args);
        profile.session_store = Some(known.store.clone());
        profile.session_format = known.format;
    }
    if profile.session_title.is_none()
        && profile.session_store.as_deref() == Some(known.store.as_str())
    {
        profile.session_title = known.title;
    }
    if profile.session_id_args.is_none() {
        profile.session_id_args = known.session_id_args;
    }
    if profile.prompt_args.is_none() {
        profile.prompt_args = Some(known.prompt_args);
    }
    if profile.limit_markers.is_none() {
        profile.limit_markers = known.limit_markers;
    }
}

/// The profiles a fresh install starts with: the chat agents, in preference order. The
/// standalone Gemini CLI is not one (Gemini is reached through agy).
fn default_profiles() -> Vec<Profile> {
    ["Claude", "Antigravity", "Codex"]
        .iter()
        .map(|name| {
            let cmd = if *name == "Antigravity" {
                "agy".to_string()
            } else {
                name.to_lowercase()
            };
            let mut profile = Profile {
                name: (*name).to_string(),
                command: cmd,
                ..Profile::default()
            };
            apply_known_settings(&mut profile);
            profile
        })
        .collect()
}

/// Where an indicator gets its state from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum IndicatorSource {
    File {
        path: String,
    },
    Command {
        argv: Vec<String>,
        #[serde(default = "default_indicator_timeout")]
        timeout_secs: u64,
    },
}

fn default_indicator_timeout() -> u64 {
    10
}

/// What clicking an indicator does.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum IndicatorAction {
    #[default]
    ShowOutput,
    SendToTerminal,
}

/// A header-bar status light driven by a file or a command.
///
/// Replaces a single hard-coded Ansible-drift button that read a path which no
/// longer existed — and, because a missing file read as "no drift", reported
/// itself permanently green. Nothing here can do that: an unreadable source is
/// its own state with its own icon.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Indicator {
    #[serde(alias = "name")]
    pub label: String,
    pub source: IndicatorSource,
    #[serde(default)]
    pub refresh_secs: Option<u64>,
    #[serde(default = "default_icon_ok", alias = "icon")]
    pub icon_ok: String,
    #[serde(default = "default_icon_warn")]
    pub icon_warn: String,
    #[serde(default = "default_icon_unknown")]
    pub icon_unknown: String,
    #[serde(default)]
    pub action: IndicatorAction,
}

fn default_icon_ok() -> String {
    "at-security-high-symbolic".to_string()
}
fn default_icon_warn() -> String {
    "at-dialog-warning-symbolic".to_string()
}
fn default_icon_unknown() -> String {
    "at-dialog-question-symbolic".to_string()
}

pub const MAX_INDICATORS: usize = 5;

/// The app's colours: the desktop's own, or one of the bundled palettes.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeChoice {
    System,
    #[default]
    #[serde(alias = "antigravity")]
    AgentTerminal,
    Dracula,
    Nord,
    GruvboxDark,
    SolarizedDark,
    OneDark,
    Monokai,
    AgentTerminalLight,
    SolarizedLight,
    GruvboxLight,
    OneLight,
    GithubLight,
    Automatic,
}

/// The two schemes [`ThemeChoice::Automatic`] switches between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePair {
    pub light: ThemeChoice,
    pub dark: ThemeChoice,
}

impl Default for ThemePair {
    fn default() -> Self {
        Self {
            light: ThemeChoice::AgentTerminalLight,
            dark: ThemeChoice::AgentTerminal,
        }
    }
}

impl ThemePair {
    /// The member for the desktop's preference: the dark one when it prefers dark.
    pub fn pick(self, desktop_dark: bool) -> ThemeChoice {
        if desktop_dark {
            self.dark
        } else {
            self.light
        }
    }
}

/// A `theme` this build does not know (a later version's scheme) loads as the default theme
/// instead of failing the whole file, which would reset every setting.
fn tolerant_theme<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ThemeChoice, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(value.clone()).unwrap_or_else(|_| {
        warn!("unknown theme {value}; using the default theme");
        ThemeChoice::default()
    }))
}

/// One member of the Automatic pair from the file: a scheme of the slot's polarity, else (an
/// unknown name, a scheme of the other polarity, the system theme or Automatic itself) the
/// slot's default, so a hand edit never resets the rest of the file.
fn pair_member(value: &serde_json::Value, light: bool) -> ThemeChoice {
    let default = ThemePair::default().pick(!light);
    match serde_json::from_value::<ThemeChoice>(value.clone()) {
        Ok(choice) if choice.is_light() == Some(light) => choice,
        _ => {
            let slot = if light { "theme_light" } else { "theme_dark" };
            warn!(
                "{slot} {value} is not a {} scheme; using {default}",
                if light { "light" } else { "dark" }
            );
            default
        }
    }
}

fn tolerant_light_theme<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ThemeChoice, D::Error> {
    Ok(pair_member(&serde_json::Value::deserialize(d)?, true))
}

fn tolerant_dark_theme<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ThemeChoice, D::Error> {
    Ok(pair_member(&serde_json::Value::deserialize(d)?, false))
}

/// The context warning as its percentage (0 for never), the shape the file keeps.
fn serialize_context_warning<S: serde::Serializer>(
    warning: &agent_core::context_meter::ContextWarning,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.serialize_u8(warning.percent())
}

/// A `context_warning` that is not one of the offered choices (a hand-edited 42, a string)
/// loads as the default instead of failing the whole file; the next save writes the default.
fn tolerant_context_warning<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<agent_core::context_meter::ContextWarning, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let chosen = value
        .as_u64()
        .and_then(|n| u8::try_from(n).ok())
        .and_then(agent_core::context_meter::ContextWarning::from_percent);
    Ok(chosen.unwrap_or_else(|| {
        warn!("context_warning {value} is not 0, 60, 75 or 90; using the default (75)");
        agent_core::context_meter::ContextWarning::default()
    }))
}

impl std::fmt::Display for ThemeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            ThemeChoice::System => "Use System Theme",
            ThemeChoice::AgentTerminal => "Agent Terminal",
            ThemeChoice::Dracula => "Dracula",
            ThemeChoice::Nord => "Nord",
            ThemeChoice::GruvboxDark => "Gruvbox Dark",
            ThemeChoice::SolarizedDark => "Solarized Dark",
            ThemeChoice::OneDark => "One Dark",
            ThemeChoice::Monokai => "Monokai",
            ThemeChoice::AgentTerminalLight => "Agent Terminal Light",
            ThemeChoice::SolarizedLight => "Solarized Light",
            ThemeChoice::GruvboxLight => "Gruvbox Light",
            ThemeChoice::OneLight => "One Light",
            ThemeChoice::GithubLight => "GitHub Light",
            ThemeChoice::Automatic => "Match Desktop: Light and Dark",
        };
        f.write_str(name)
    }
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 14] = [
        ThemeChoice::System,
        ThemeChoice::AgentTerminal,
        ThemeChoice::Dracula,
        ThemeChoice::Nord,
        ThemeChoice::GruvboxDark,
        ThemeChoice::SolarizedDark,
        ThemeChoice::OneDark,
        ThemeChoice::Monokai,
        ThemeChoice::AgentTerminalLight,
        ThemeChoice::SolarizedLight,
        ThemeChoice::GruvboxLight,
        ThemeChoice::OneLight,
        ThemeChoice::GithubLight,
        ThemeChoice::Automatic,
    ];

    /// Whether the bundled palette is light (`Some(true)`) or dark (`Some(false)`); `None` for
    /// the system theme and Automatic, whose polarity is the desktop's. The match is
    /// exhaustive, so a new variant must be classified.
    pub fn is_light(self) -> Option<bool> {
        match self {
            ThemeChoice::System | ThemeChoice::Automatic => None,
            ThemeChoice::AgentTerminal
            | ThemeChoice::Dracula
            | ThemeChoice::Nord
            | ThemeChoice::GruvboxDark
            | ThemeChoice::SolarizedDark
            | ThemeChoice::OneDark
            | ThemeChoice::Monokai => Some(false),
            ThemeChoice::AgentTerminalLight
            | ThemeChoice::SolarizedLight
            | ThemeChoice::GruvboxLight
            | ThemeChoice::OneLight
            | ThemeChoice::GithubLight => Some(true),
        }
    }

    /// The schemes one slot of the Automatic pair offers, in display order: every light one, or
    /// every dark one. Taken from [`Self::ALL`] by [`Self::is_light`], so it needs no array of
    /// its own.
    pub fn pair_choices(light: bool) -> Vec<ThemeChoice> {
        Self::ALL
            .into_iter()
            .filter(|t| t.is_light() == Some(light))
            .collect()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(default)]
/// Persisted settings.
///
/// `#[serde(default)]` is a container attribute here, so any field missing from
/// the file falls back to that field's value in [`TerminalConfig::default`] — not
/// to the field type's own default, which would silently turn an absent
/// `scrollback_lines` into 0 rather than 10000. This is what lets settings be
/// added and retired without invalidating existing config files.
pub struct TerminalConfig {
    pub local_defaults: agent_core::local_context::LocalDefaults,
    pub scrollback_lines: u32,
    pub font_scale: f64,
    pub cli_client: CliClient,
    pub starting_directory: String,
    #[serde(deserialize_with = "tolerant_theme")]
    pub theme: ThemeChoice,
    #[serde(deserialize_with = "tolerant_light_theme")]
    pub theme_light: ThemeChoice,
    #[serde(deserialize_with = "tolerant_dark_theme")]
    pub theme_dark: ThemeChoice,
    pub profiles: Vec<Profile>,
    pub default_profile: Option<String>,
    pub font: String,
    pub cursor_shape: CursorShapeChoice,
    pub cursor_blink: bool,
    pub notify_on_bell: bool,
    pub notify_on_quota: bool,
    #[serde(default = "default_true")]
    pub schedules_enabled: bool,
    #[serde(default = "default_true")]
    pub notify_scheduled: bool,
    pub announce_events: bool,
    pub check_updates_on_startup: bool,
    pub continue_after_limit: bool,
    #[serde(
        serialize_with = "serialize_context_warning",
        deserialize_with = "tolerant_context_warning"
    )]
    pub context_warning: agent_core::context_meter::ContextWarning,
    pub spend_warn_enabled: bool,
    pub spend_warn_daily: Option<f64>,
    pub spend_warn_monthly: Option<f64>,
    pub restore_session: bool,
    pub checkpoints: bool,
    pub diff_panel_visible: bool,
    pub worktree_root: String,
    #[serde(default)]
    pub default_merge_method: MergeMethod,
    pub indicators: Vec<Indicator>,
    #[serde(default)]
    pub turn_command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_tool: Option<DiffTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor: Option<EditorTool>,
    pub diffs_expanded: bool,
    pub clear_env: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<agent_core::adapter::Driver>,
    pub sidebar_collapsed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes_width: Option<u32>,
    pub skip_load_animation: bool,
    pub reopen_last_thread: bool,
    #[serde(default = "default_true")]
    pub list_outside_sessions: bool,
    #[serde(default = "default_true")]
    pub pattern_auto_approval: bool,
    #[serde(default = "default_true")]
    pub confirm_rule_modification: bool,
    #[serde(default = "default_true")]
    pub suggest_quick_replies: bool,
    #[serde(default = "default_true")]
    pub worker_sandboxed_commands: bool,
    pub permission_sources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_tags_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_model_tags_path: Option<String>,
    pub remote_hosts: Vec<agent_core::remote::RemoteHost>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub saved_prompts: Vec<agent_core::saved_prompts::SavedPrompt>,
    #[serde(skip)]
    first_run: std::cell::Cell<bool>,
    #[serde(skip)]
    disk_stamp: std::cell::Cell<Option<DiskStamp>>,
    #[serde(skip)]
    save_blocked: std::cell::Cell<bool>,
    #[serde(skip)]
    refused_stamp: std::cell::Cell<Option<DiskStamp>>,
    #[serde(skip)]
    ids_assigned: std::cell::Cell<bool>,
}

/// The permission sources typed in Settings, `:`-separated like `PATH`: each an absolute path or
/// one starting `~/`, naming a file that exists. Blank is no sources. The error names the first
/// entry that cannot be used, so the previous setting stays in force until it is fixed.
pub fn parse_permission_sources(text: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for entry in text.split(':').map(str::trim).filter(|e| !e.is_empty()) {
        if !(entry.starts_with('/') || entry.starts_with("~/")) {
            return Err(format!("{entry} is not an absolute path (or ~/…)"));
        }
        let path = PathBuf::from(crate::utils::expand_tilde(entry));
        if !path.is_file() {
            return Err(format!("{entry} is not an existing file"));
        }
        if !out.iter().any(|e| e == entry) {
            out.push(entry.to_owned());
        }
    }
    Ok(out)
}

/// What a free-text settings row does with its text ([`field_change`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldChange<T> {
    Invalid(String),
    Keep,
    Persist(T),
}

/// The rule for a free-text settings row: validate on every change, persist only on commit.
///
/// `parsed` is the row's text as parsed. `saved` is the value in use, and `commit` says
/// whether the user committed the text (Enter, the apply button, focus leaving the row, or the
/// dialog closing) rather than still typing. A valid draft is never written while it is being
/// typed, so a half-typed value never reaches the config (or restarts an agent). An invalid
/// text is reported both while typing and on commit, and the saved value is kept.
pub fn field_change<T: PartialEq>(
    parsed: Result<T, String>,
    saved: &T,
    commit: bool,
) -> FieldChange<T> {
    match parsed {
        Err(reason) => FieldChange::Invalid(reason),
        Ok(value) if commit && value != *saved => FieldChange::Persist(value),
        Ok(_) => FieldChange::Keep,
    }
}

impl TerminalConfig {
    /// The schemes [`ThemeChoice::Automatic`] switches between.
    pub fn theme_pair(&self) -> ThemePair {
        ThemePair {
            light: self.theme_light,
            dark: self.theme_dark,
        }
    }

    /// [`Self::permission_sources`] as paths (`~/` expanded), for the import and export code.
    pub fn permission_source_paths(&self) -> Vec<PathBuf> {
        self.permission_sources
            .iter()
            .map(|s| PathBuf::from(crate::utils::expand_tilde(s)))
            .collect()
    }
}

/// Identifies one version of a file on disk. The inode catches an editor
/// that saves by renaming a new file into place; the length catches a write
/// within one coarse timestamp tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskStamp {
    modified: std::time::SystemTime,
    len: u64,
    inode: u64,
}

fn disk_stamp(path: &Path) -> Option<DiskStamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    Some(DiskStamp {
        modified: meta.modified().ok()?,
        len: meta.len(),
        inode: meta.ino(),
    })
}

/// What [`TerminalConfig::check_disk`] found.
pub enum DiskChange {
    Unchanged,
    Updated(Box<TerminalConfig>),
    Invalid(String),
}

#[cfg(not(test))]
static LOAD_PROBLEM: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    static LOAD_PROBLEM: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Takes the reason the settings could not be loaded or saved, if they could not.
pub fn take_load_problem() -> Option<String> {
    #[cfg(not(test))]
    {
        LOAD_PROBLEM.lock().ok()?.take()
    }
    #[cfg(test)]
    LOAD_PROBLEM.with(|slot| slot.borrow_mut().take())
}

fn report_load_problem(problem: String) {
    warn!("{problem}");
    #[cfg(not(test))]
    if let Ok(mut slot) = LOAD_PROBLEM.lock() {
        *slot = Some(problem);
    }
    #[cfg(test)]
    LOAD_PROBLEM.with(|slot| *slot.borrow_mut() = Some(problem));
}

/// Copies `path` to `<name>.<tag>-<nanos>` beside it, so a file about to be
/// replaced is kept rather than lost. `None` if the copy failed.
///
/// An identical copy already kept is reused, so a file that stays broken
/// across launches leaves one copy rather than one per launch. The copy is
/// written `0600`, like the config itself.
fn keep_copy(path: &Path, tag: &str) -> Option<PathBuf> {
    let content = match fs::read(path) {
        Ok(content) => content,
        Err(err) => {
            warn!("Could not keep a copy of {}: {err}", path.display());
            return None;
        }
    };
    let prefix = format!("{}.{tag}-", path.file_name()?.to_string_lossy());
    let existing = path.parent().and_then(|dir| {
        fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
            })
            .filter(|p| reusable_copy(p))
            .find(|p| fs::read(p).is_ok_and(|kept| kept == content))
    });
    if let Some(existing) = existing {
        if make_private(&existing) {
            return Some(existing);
        }
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let copy = path.with_file_name(format!("{prefix}{nanos}"));
    match agent_kit::fsutil::write_private_atomic(&copy, &content) {
        Ok(()) => Some(copy),
        Err(err) => {
            warn!("Could not keep a copy of {}: {err}", path.display());
            None
        }
    }
}

/// Whether a file named as a kept copy may be reused: a regular file with one link (not a
/// symlink or a hard link, so neither its contents nor a mode change reach another path) owned
/// by this user.
fn reusable_copy(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).is_ok_and(|m| {
        m.file_type().is_file() && m.uid() == agent_kit::fsutil::effective_uid() && m.nlink() == 1
    })
}

/// Narrows a kept copy to `0600` when it is wider, through a handle opened without following a
/// symlink, so the mode change lands on the very file checked. `false` when it cannot be done.
fn make_private(path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.file_type().is_file()
        || meta.uid() != agent_kit::fsutil::effective_uid()
        || meta.nlink() != 1
    {
        return false;
    }
    meta.permissions().mode() & 0o077 == 0
        || file
            .set_permissions(fs::Permissions::from_mode(0o600))
            .is_ok()
}

thread_local! {
    static QUICK_REPLIES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether quick replies are on right now (see [`TerminalConfig::suggest_quick_replies`]).
pub fn quick_replies_on() -> bool {
    QUICK_REPLIES.with(std::cell::Cell::get)
}

/// Records the setting where [`quick_replies_on`] reads it.
pub fn mirror_quick_replies(on: bool) {
    QUICK_REPLIES.with(|c| c.set(on));
}

/// Hands the approval switches to the gates that read them without a window.
///
/// The policy is process-wide and last-writer-wins: each window sets it from its own config
/// on load and on change, and the settings file monitor keeps the windows in step.
pub fn mirror_approval_policy(config: &TerminalConfig) {
    crate::always_allow::set_saved_rules_enabled(config.pattern_auto_approval);
    crate::always_allow::set_confirm_rule_modification(config.confirm_rule_modification);
}

const fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

/// Variables stripped from a session's inherited environment by default.
///
/// Sessions inherit the terminal's whole environment on purpose — that is how
/// nvm- and asdf-managed CLIs stay reachable. But when the terminal is itself
/// launched from inside an agent session, the *parent session's* identity comes
/// along with it, and the CLI we spawn concludes it is a nested child of that
/// session. The visible symptom is Claude Code disabling transcript saving with
/// "inherited CLAUDE_CODE_CHILD_SESSION marker".
///
/// That is not an exotic case for this application: launching it from a terminal
/// where you are already running an agent, or developing it, does exactly this.
///
/// The list is deliberately specific rather than a blanket `CLAUDE_CODE_*` sweep.
/// That prefix also covers authentication (`CLAUDE_CODE_OAUTH_TOKEN`), provider
/// selection (`CLAUDE_CODE_USE_BEDROCK`) and user preferences
/// (`CLAUDE_CODE_ENABLE_TELEMETRY`) — settings people deliberately export and
/// would be baffled to lose. Every name here was taken from the installed CLI's
/// own string table, and each identifies a session or connects to one.
pub fn default_clear_env() -> Vec<String> {
    [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_BRIDGE_SESSION_ID",
        "CLAUDE_CODE_CLOUD_SESSION_ID",
        "CLAUDE_CODE_REMOTE_SESSION_ID",
        "CLAUDE_CODE_REMOTE_SESSION_UUID",
        "CLAUDE_SESSION_ID",
        "CLAUDE_PID",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_CODE_PROCESS_WRAPPER",
        "CLAUDE_CODE_SPAWN_TIMESTAMP_MS",
        "CLAUDE_CODE_AGENT",
        "CLAUDE_CODE_SUPERVISED",
        "CLAUDE_CODE_TASK_LIST_ID",
        "CLAUDE_CODE_TRIGGER_ID",
        "CLAUDE_CODE_WORKER_EPOCH",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

/// The terminal cursor shape.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CursorShapeChoice {
    #[default]
    Block,
    Ibeam,
    Underline,
}

impl std::fmt::Display for CursorShapeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CursorShapeChoice::Block => "Block",
            CursorShapeChoice::Ibeam => "I-beam",
            CursorShapeChoice::Underline => "Underline",
        })
    }
}

impl CursorShapeChoice {
    pub const ALL: [CursorShapeChoice; 3] = [
        CursorShapeChoice::Block,
        CursorShapeChoice::Ibeam,
        CursorShapeChoice::Underline,
    ];
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            local_defaults: Default::default(),
            scrollback_lines: 10000,
            font_scale: 1.0,
            cli_client: CliClient::default(),
            starting_directory: String::new(),
            theme: ThemeChoice::default(),
            theme_light: ThemePair::default().light,
            theme_dark: ThemePair::default().dark,
            profiles: default_profiles(),
            default_profile: None,
            font: "JetBrains Mono, Fira Code, Monospace 11".to_string(),
            cursor_shape: CursorShapeChoice::default(),
            cursor_blink: true,
            notify_on_bell: false,
            notify_on_quota: true,
            schedules_enabled: true,
            notify_scheduled: true,
            announce_events: true,
            check_updates_on_startup: true,
            continue_after_limit: true,
            context_warning: agent_core::context_meter::ContextWarning::default(),
            spend_warn_enabled: false,
            spend_warn_daily: None,
            spend_warn_monthly: None,
            restore_session: false,
            checkpoints: true,
            diff_panel_visible: false,
            worktree_root: String::new(),
            default_merge_method: MergeMethod::default(),
            indicators: Vec::new(),
            turn_command: None,
            diff_tool: None,
            editor: None,
            diffs_expanded: false,
            clear_env: default_clear_env(),
            default_agent: None,
            sidebar_collapsed: false,
            sidebar_width: None,
            changes_width: None,
            skip_load_animation: false,
            reopen_last_thread: false,
            list_outside_sessions: true,
            pattern_auto_approval: true,
            confirm_rule_modification: true,
            suggest_quick_replies: true,
            worker_sandboxed_commands: true,
            permission_sources: Vec::new(),
            model_tags_path: None,
            user_model_tags_path: None,
            remote_hosts: Vec::new(),
            saved_prompts: Vec::new(),
            first_run: std::cell::Cell::default(),
            disk_stamp: std::cell::Cell::default(),
            save_blocked: std::cell::Cell::default(),
            refused_stamp: std::cell::Cell::default(),
            ids_assigned: std::cell::Cell::default(),
        }
    }
}

/// One restored tab: which profile it ran and where.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionTab {
    #[serde(default)]
    pub profile: Option<String>,
    pub dir: String,
}

/// The tabs that were open when the window last closed.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(default)]
pub struct SessionState {
    pub tabs: Vec<SessionTab>,
    pub selected: usize,
}

impl SessionState {
    pub const MAX_TABS: usize = 20;

    fn path() -> PathBuf {
        TerminalConfig::config_dir().join("session.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    /// Reads the session file. Anything unreadable or unparseable yields an empty
    /// session — starting fresh is always safe, so a bad file must never be fatal.
    fn load_from(path: &Path) -> Self {
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&content) {
            Ok(mut state) => {
                if state.tabs.len() > Self::MAX_TABS {
                    warn!(
                        "Session file lists {} tabs; restoring the first {}",
                        state.tabs.len(),
                        Self::MAX_TABS
                    );
                    state.tabs.truncate(Self::MAX_TABS);
                }
                if state.selected >= state.tabs.len() {
                    state.selected = 0;
                }
                state
            }
            Err(e) => {
                warn!("Ignoring unreadable session file: {e}");
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        self.save_to(&Self::path());
    }

    fn save_to(&self, path: &Path) {
        match serde_json::to_string_pretty(self) {
            Ok(content) => {
                if let Err(e) = TerminalConfig::replace_atomically(path, content.as_bytes()) {
                    warn!("Failed to write session to {}: {}", path.display(), e);
                }
            }
            Err(e) => warn!("Failed to serialize session: {e}"),
        }
    }
}

impl TerminalConfig {
    /// The spending warning amounts in force: none while the warning is off. An amount a
    /// hand-edited file holds that the Settings row would refuse (not a positive number) warns
    /// of nothing, never of everything.
    pub fn spend_budget(&self) -> agent_core::spend::Budget {
        let valid = |v: Option<f64>| v.filter(|n| n.is_finite() && *n > 0.0);
        if !self.spend_warn_enabled {
            return agent_core::spend::Budget::default();
        }
        agent_core::spend::Budget {
            daily: valid(self.spend_warn_daily),
            monthly: valid(self.spend_warn_monthly),
        }
    }

    /// The base directory for user configuration.
    ///
    /// Honours `XDG_CONFIG_HOME` per the XDG Base Directory specification, which
    /// this previously ignored in favour of a hardcoded `~/.config` — so anyone
    /// who had relocated their config directory silently got a second one. It is
    /// also what makes an isolated instance possible:
    ///
    /// ```text
    /// XDG_CONFIG_HOME=/tmp/scratch agent-terminal
    /// ```
    ///
    /// Both the current and the pre-2.0 directory hang off this, so an override
    /// moves the migration source with it rather than leaving it pointed at the
    /// real home directory.
    fn config_home() -> PathBuf {
        Self::config_home_from(
            std::env::var("XDG_CONFIG_HOME").ok(),
            std::env::var("HOME").ok(),
        )
    }

    /// The resolution itself, with the environment passed in.
    ///
    /// Injected rather than read here so it can be tested without mutating
    /// process-global state, the same way CLI detection takes its environment as
    /// parameters.
    fn config_home_from(xdg_config_home: Option<String>, home: Option<String>) -> PathBuf {
        if let Some(dir) = xdg_config_home.filter(|d| Path::new(d).is_absolute()) {
            return PathBuf::from(dir);
        }
        PathBuf::from(home.unwrap_or_else(|| "/".to_string())).join(".config")
    }

    pub fn config_dir() -> PathBuf {
        let dir = Self::config_home().join("agent-terminal");
        if !dir.exists() {
            let _ = fs::create_dir_all(&dir);
        }
        dir
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.json")
    }

    /// The model tag file: [`Self::model_tags_path`] with `~/` expanded, or
    /// `<config dir>/model-tags.json` when it is unset or blank.
    pub fn model_tags_file(&self) -> PathBuf {
        Self::model_tags_file_in(
            self.model_tags_path.as_deref(),
            &Self::config_home().join("agent-terminal"),
        )
    }

    /// [`Self::model_tags_file`] with the config directory passed in (tests).
    fn model_tags_file_in(set: Option<&str>, config_dir: &Path) -> PathBuf {
        match set.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => PathBuf::from(crate::utils::expand_tilde(p)),
            None => config_dir.join("model-tags.json"),
        }
    }

    /// The user's own tag file: [`Self::user_model_tags_path`] with `~/` expanded, or
    /// `<config dir>/model-tags.user.json` when it is unset or blank.
    pub fn user_model_tags_file(&self) -> PathBuf {
        Self::user_model_tags_file_in(
            self.user_model_tags_path.as_deref(),
            &Self::config_home().join("agent-terminal"),
        )
    }

    /// [`Self::user_model_tags_file`] with the config directory passed in (tests).
    fn user_model_tags_file_in(set: Option<&str>, config_dir: &Path) -> PathBuf {
        match set.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => PathBuf::from(crate::utils::expand_tilde(p)),
            None => config_dir.join("model-tags.user.json"),
        }
    }

    /// The pre-2.0 configuration directory, kept only so settings can be carried
    /// across the rename.
    fn legacy_config_path() -> PathBuf {
        Self::config_home()
            .join("antigravity-terminal")
            .join("config.json")
    }

    pub fn load() -> Self {
        Self::load_or_migrate(&Self::config_path(), &Self::legacy_config_path())
    }

    /// Loads the config, adopting a pre-rename one the first time if present.
    ///
    /// The old file is deliberately left in place rather than moved. Deleting it
    /// would make a rollback to v1.x — which is `apt install antigravity-terminal`,
    /// a *different package* — come up with no settings at all. Leaving it costs
    /// one stale file and keeps the downgrade path intact.
    fn load_or_migrate(path: &Path, legacy_path: &Path) -> Self {
        if !path.exists() && !legacy_path.exists() {
            let config = Self::default();
            config.first_run.set(true);
            return config;
        }
        if !path.exists() && legacy_path.exists() {
            match Self::read_config(legacy_path) {
                Ok(Some(migrated)) => {
                    warn!(
                        "Adopting settings from {} into {} (the original is left in place)",
                        legacy_path.display(),
                        path.display()
                    );
                    migrated.save_to(path);
                    return migrated;
                }
                Ok(None) => {}
                Err(problem) => {
                    report_load_problem(format!(
                        "Your previous settings at {} {problem}, so defaults are in use and \
                         nothing will be saved this session. Fix that file and relaunch to \
                         carry it over.",
                        legacy_path.display()
                    ));
                    let config = Self::load_from(path);
                    config.save_blocked.set(true);
                    return config;
                }
            }
        }
        Self::load_from(path)
    }

    /// Fills in anything a pre-2.0 config could not have carried.
    ///
    /// A 1.x file has no `profiles` and no `default_profile`, but it does have a
    /// `cli_client`. Dropping that on the floor would silently move a user who had
    /// pinned Gemini back to auto-detection, so it is translated into the
    /// equivalent profile selection instead.
    fn normalize(mut self) -> Self {
        if self.profiles.is_empty() {
            self.profiles = default_profiles();
        }

        self.font_scale = crate::style::clamp_text_scale(self.font_scale);

        if !self.profiles.iter().any(|p| p.name == "Antigravity") {
            for profile in &mut self.profiles {
                if profile.name == "Agy" {
                    profile.name = "Antigravity".to_string();
                }
            }
            if self.default_profile.as_deref() == Some("Agy") {
                self.default_profile = Some("Antigravity".to_string());
            }
        }

        let mut taken: std::collections::HashSet<String> =
            self.profiles.iter().map(|p| p.name.clone()).collect();
        let mut seen = std::collections::HashSet::new();
        for profile in &mut self.profiles {
            if seen.insert(profile.name.clone()) {
                continue;
            }
            let original = profile.name.clone();
            let unique = (2..)
                .map(|n| format!("{original} ({n})"))
                .find(|name| !taken.contains(name))
                .unwrap_or_else(|| original.clone());
            warn!("Profile name '{original}' is used twice; the second is now '{unique}'");
            taken.insert(unique.clone());
            seen.insert(unique.clone());
            profile.name = unique;
        }

        self.repair_profile_ids();

        for profile in &mut self.profiles {
            apply_known_settings(profile);
        }

        if self.default_profile.is_none() && self.cli_client != CliClient::Auto {
            let carried = self.cli_client.to_string();
            if self.profiles.iter().any(|p| p.name == carried) {
                warn!("Carrying the 1.x '{carried}' client selection over to profiles");
                self.default_profile = Some(carried);
            }
        }

        if let Some(name) = &self.default_profile {
            if !self.profiles.iter().any(|p| &p.name == name) {
                warn!("Configured default profile '{name}' does not exist; using auto-detection");
                self.default_profile = None;
            }
        }

        let problems = agent_core::saved_prompts::problems(
            &self.saved_prompts,
            agent_core::commands::builtins(),
            crate::utils::expand_tilde,
        );
        for (prompt, problem) in self.saved_prompts.iter().zip(problems) {
            if let Some(problem) = problem {
                warn!(
                    "Saved prompt '{}' is not offered: {problem}",
                    agent_core::redact::redact(prompt.name.trim())
                );
            }
        }

        let mut aliases = std::collections::HashSet::new();
        self.remote_hosts.retain(|host| {
            if !host.is_valid() {
                warn!("Ignoring remote machine with an invalid name or label");
                return false;
            }
            if !aliases.insert(host.alias.clone()) {
                warn!(
                    "Remote machine '{}' is listed twice; keeping the first",
                    host.alias
                );
                return false;
            }
            true
        });

        self
    }

    /// Adds a machine to [`Self::remote_hosts`], refusing an invalid alias or label and one
    /// already listed. Nothing changes on a refusal.
    pub fn add_remote_host(&mut self, alias: &str, label: &str) -> Result<(), String> {
        let host = agent_core::remote::RemoteHost::new(alias, label)?;
        if self.remote_hosts.iter().any(|h| h.alias == host.alias) {
            return Err(format!("{} is already listed", host.alias));
        }
        self.remote_hosts.push(host);
        Ok(())
    }

    /// Renames the machine at `index`; `Ok(false)` when it already had that alias. Refuses an
    /// invalid alias or one another machine has, leaving the list as it was.
    pub fn set_remote_alias(&mut self, index: usize, alias: &str) -> Result<bool, String> {
        let alias = alias.trim();
        agent_core::remote::validate_alias(alias)?;
        if self
            .remote_hosts
            .iter()
            .enumerate()
            .any(|(i, h)| i != index && h.alias == alias)
        {
            return Err(format!("{alias} is already listed"));
        }
        let host = self
            .remote_hosts
            .get_mut(index)
            .ok_or_else(|| "That machine is no longer listed".to_owned())?;
        if host.alias == alias {
            return Ok(false);
        }
        host.alias = alias.to_owned();
        Ok(true)
    }

    /// Relabels the machine at `index`; `Ok(false)` when the label is unchanged.
    pub fn set_remote_label(&mut self, index: usize, label: &str) -> Result<bool, String> {
        let label = label.trim();
        agent_core::remote::validate_label(label)?;
        let host = self
            .remote_hosts
            .get_mut(index)
            .ok_or_else(|| "That machine is no longer listed".to_owned())?;
        if host.label == label {
            return Ok(false);
        }
        host.label = label.to_owned();
        Ok(true)
    }

    /// Adds a saved prompt at the end of [`Self::saved_prompts`], refusing one that is not valid
    /// whole (name, text, folder) or whose name and folder another prompt has. The name and
    /// folder are trimmed (a blank folder is every folder), the text kept exactly, and the
    /// prompt given an id. Nothing changes on a refusal.
    pub fn add_saved_prompt(
        &mut self,
        mut prompt: agent_core::saved_prompts::SavedPrompt,
    ) -> Result<(), String> {
        prompt.name = prompt.name.trim().to_owned();
        prompt.folder = prompt
            .folder
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty());
        if let Some(why) = agent_core::saved_prompts::candidate_problem(
            &self.saved_prompts,
            None,
            &prompt,
            agent_core::commands::builtins(),
            crate::utils::expand_tilde,
        ) {
            return Err(why);
        }
        if prompt.id.is_empty() {
            prompt.id = new_saved_prompt_id();
        }
        self.saved_prompts.push(prompt);
        Ok(())
    }

    /// Renames the saved prompt at `index`; `Ok(false)` when it already had that name. Refuses
    /// an invalid name, a built-in's, or one another prompt has for the same folder, leaving
    /// the prompt as it was. Only the name is checked: a prompt that was already not valid
    /// for another reason stays so, and stays in the file.
    pub fn set_saved_prompt_name(&mut self, index: usize, name: &str) -> Result<bool, String> {
        let name = name.trim();
        let prompt = self
            .saved_prompts
            .get(index)
            .ok_or_else(|| "That saved prompt is no longer there".to_owned())?;
        if let Some(why) = agent_core::saved_prompts::name_problem(
            &self.saved_prompts,
            Some(index),
            name,
            prompt.folder.as_deref(),
            agent_core::commands::builtins(),
            crate::utils::expand_tilde,
        ) {
            return Err(why);
        }
        let prompt = &mut self.saved_prompts[index];
        if prompt.name == name {
            return Ok(false);
        }
        prompt.name = name.to_owned();
        Ok(true)
    }

    /// Replaces the text of the saved prompt at `index`, kept exactly; `Ok(false)` when it is
    /// unchanged. Refuses blank text or text over the size cap.
    pub fn set_saved_prompt_body(&mut self, index: usize, body: &str) -> Result<bool, String> {
        agent_core::saved_prompts::validate_body(body)?;
        let prompt = self
            .saved_prompts
            .get_mut(index)
            .ok_or_else(|| "That saved prompt is no longer there".to_owned())?;
        if prompt.body == body {
            return Ok(false);
        }
        prompt.body = body.to_owned();
        Ok(true)
    }

    /// Limits the saved prompt at `index` to `folder` (blank: every folder); `Ok(false)` when
    /// that is already its scope. Refuses a folder that is not absolute once `~/` is expanded,
    /// and a scope where another prompt already has its name.
    pub fn set_saved_prompt_folder(&mut self, index: usize, folder: &str) -> Result<bool, String> {
        let folder = Some(folder.trim()).filter(|f| !f.is_empty());
        let prompt = self
            .saved_prompts
            .get(index)
            .ok_or_else(|| "That saved prompt is no longer there".to_owned())?;
        if let Some(why) = agent_core::saved_prompts::folder_problem(
            &self.saved_prompts,
            Some(index),
            &prompt.name,
            folder,
            crate::utils::expand_tilde,
        ) {
            return Err(why);
        }
        let prompt = &mut self.saved_prompts[index];
        if prompt.folder.as_deref() == folder {
            return Ok(false);
        }
        prompt.folder = folder.map(str::to_owned);
        Ok(true)
    }

    /// Copies the saved prompt at `index` just after it, under a name no prompt has, with a new
    /// id. Returns the copy's index. Refused past the prompt count cap.
    pub fn duplicate_saved_prompt(&mut self, index: usize) -> Result<usize, String> {
        let prompt = self
            .saved_prompts
            .get(index)
            .ok_or_else(|| "That saved prompt is no longer there".to_owned())?;
        if self.saved_prompts.len() >= agent_core::saved_prompts::MAX_PROMPTS {
            return Err(format!(
                "There can be at most {} saved prompts",
                agent_core::saved_prompts::MAX_PROMPTS
            ));
        }
        let copy = agent_core::saved_prompts::SavedPrompt {
            id: new_saved_prompt_id(),
            name: agent_core::saved_prompts::copy_name(&self.saved_prompts, &prompt.name),
            ..prompt.clone()
        };
        self.saved_prompts.insert(index + 1, copy);
        Ok(index + 1)
    }

    /// Takes the saved prompt at `index` out of the list, valid or not, and returns it (so it
    /// can be put back with [`Self::restore_saved_prompt`]).
    pub fn remove_saved_prompt(
        &mut self,
        index: usize,
    ) -> Option<agent_core::saved_prompts::SavedPrompt> {
        (index < self.saved_prompts.len()).then(|| self.saved_prompts.remove(index))
    }

    /// Puts a removed saved prompt back at `index` (or the end), exactly as it was: an undo
    /// never changes what it restores, and one that was not valid (a hand edit) may come back
    /// as it was. Refused, leaving the list as it is, when another prompt now has its name for
    /// the same folder (the one added meanwhile would stop being offered) or the list is full.
    pub fn restore_saved_prompt(
        &mut self,
        index: usize,
        prompt: agent_core::saved_prompts::SavedPrompt,
    ) -> Result<(), String> {
        if self.saved_prompts.len() >= agent_core::saved_prompts::MAX_PROMPTS {
            return Err(format!(
                "there can be at most {} saved prompts",
                agent_core::saved_prompts::MAX_PROMPTS
            ));
        }
        if let Some(why) = agent_core::saved_prompts::clash(
            &self.saved_prompts,
            None,
            &prompt.name,
            prompt.folder.as_deref(),
            crate::utils::expand_tilde,
        ) {
            return Err(why);
        }
        let index = index.min(self.saved_prompts.len());
        self.saved_prompts.insert(index, prompt);
        Ok(())
    }

    /// Gives every profile a valid, unique id. A missing (or malformed) id is assigned once; of
    /// several profiles sharing an id the first keeps it and later ones get fresh ids. Never
    /// fails the load. Marks `ids_assigned` when anything changed, so the loader saves it.
    fn repair_profile_ids(&mut self) {
        let mut seen = std::collections::HashSet::new();
        for profile in &mut self.profiles {
            if !profile.id.is_empty() {
                if !is_valid_profile_id(&profile.id) {
                    warn!(
                        "Profile '{}' has an invalid id '{}'; assigning a new one",
                        profile.name, profile.id
                    );
                } else if seen.insert(profile.id.clone()) {
                    continue;
                } else {
                    warn!(
                        "Profile '{}' repeats id '{}'; assigning a new one",
                        profile.name, profile.id
                    );
                }
            }
            let mut fresh = new_profile_id();
            while seen.contains(&fresh) {
                fresh = new_profile_id();
            }
            seen.insert(fresh.clone());
            profile.id = fresh;
            self.ids_assigned.set(true);
        }
    }

    /// Writes the config once if loading assigned ids, so a migrated id is the id from then on
    /// rather than a new one every launch. Goes through the same atomic save as any other write.
    fn persist_assigned_ids(&self, path: &Path) {
        if self.ids_assigned.replace(false) {
            self.save_to(path);
        }
    }

    /// The profile with this id, if any.
    pub fn profile_by_id(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// The position of the profile that defines `driver`'s chat agent: the first that records
    /// it as its agent ([`Profile::driver`]) while it still runs it, else the first whose
    /// command runs it. Preferences → Agents edits this profile.
    pub fn agent_profile_index(&self, driver: agent_core::adapter::Driver) -> Option<usize> {
        let runs = |p: &Profile| profile_driver(p) == Some(driver);
        let on = |p: &Profile| runs(p) && !p.disabled && driver.is_built_in();
        self.profiles
            .iter()
            .position(on)
            .or_else(|| {
                self.profiles
                    .iter()
                    .position(|p| p.driver == Some(driver) && runs(p))
            })
            .or_else(|| self.profiles.iter().position(runs))
    }

    /// The position of the profile Preferences → Agents edits for `driver`, created when there
    /// is none. The profile found records `driver` as its agent, so an edit that gives its
    /// command another file name (typing, a wrapper) keeps it `driver`'s rather than detaching
    /// it and making the next edit create a duplicate.
    pub fn agent_profile_slot(&mut self, driver: agent_core::adapter::Driver) -> usize {
        let index = match self.agent_profile_index(driver) {
            Some(i) => i,
            None => {
                self.profiles.push(new_agent_profile(driver));
                self.profiles.len() - 1
            }
        };
        self.profiles[index].driver = Some(driver);
        index
    }

    /// The Local agent's servers: every profile that runs it, in list order. The first is the
    /// agent's own ([`Self::agent_profile`]); a thread keeps the one it was opened on.
    pub fn local_servers(&self) -> Vec<&Profile> {
        self.profiles
            .iter()
            .filter(|p| profile_driver(p) == Some(agent_core::adapter::Driver::Local))
            .collect()
    }

    /// Adds a Local server, switched on, on `kind`'s default address on this machine, with a name
    /// no other profile has. Returns its id.
    pub fn add_local_server(&mut self, kind: agent_core::provider::ProviderKind) -> String {
        let mut profile = new_agent_profile(agent_core::adapter::Driver::Local);
        profile.disabled = false;
        profile.provider = Some(agent_core::provider::ModelProvider::new(kind));
        profile.name = unique_profile_name(&self.profiles, kind.label());
        let id = profile.id.clone();
        self.profiles.push(profile);
        id
    }

    /// Removes the profile with this id; whether there was one. A default naming it is cleared,
    /// so new tabs fall back rather than name a profile that is gone.
    pub fn remove_profile(&mut self, id: &str) -> bool {
        let Some(at) = self.profiles.iter().position(|p| p.id == id) else {
            return false;
        };
        let removed = self.profiles.remove(at);
        if self.default_profile.as_deref() == Some(removed.name.as_str()) {
            self.default_profile = None;
        }
        true
    }

    /// The profile that defines `driver`'s chat agent, if one does.
    pub fn agent_profile(&self, driver: agent_core::adapter::Driver) -> Option<&Profile> {
        self.agent_profile_index(driver)
            .and_then(|i| self.profiles.get(i))
    }

    /// The profile a chat thread on `driver` runs with: the one it was opened with (`profile_id`)
    /// while that profile still runs `driver`, else `driver`'s own ([`Self::agent_profile`]). A
    /// thread switched to another agent, or whose profile was deleted or now runs another CLI,
    /// falls back rather than starting the wrong agent.
    pub fn thread_profile(
        &self,
        profile_id: Option<&str>,
        driver: agent_core::adapter::Driver,
    ) -> Option<&Profile> {
        profile_id
            .and_then(|id| self.profile_by_id(id))
            .filter(|p| profile_driver(p) == Some(driver))
            .or_else(|| self.agent_profile(driver))
    }

    /// Whether this is a first start: no settings file existed when these were loaded.
    pub fn is_first_run(&self) -> bool {
        self.first_run.get()
    }

    /// The profile the user explicitly chose, if any.
    pub fn selected_profile(&self) -> Option<&Profile> {
        let name = self.default_profile.as_ref()?;
        self.profiles.iter().find(|p| &p.name == name)
    }

    /// Loads a config from an explicit path, falling back to defaults. A missing
    /// file is expected (first run); a present-but-invalid file is logged so the
    /// user knows their settings were ignored rather than silently discarded.
    ///
    /// Falling back is only safe because the unusable file is copied aside
    /// first: the next save of any setting — even a zoom — writes the defaults
    /// over it, and a typo in a hand edit used to cost every profile and
    /// indicator that way.
    fn load_from(path: &Path) -> Self {
        let stamp = disk_stamp(path);
        let problem = match Self::read_config(path) {
            Ok(None) => return Self::default(),
            Ok(Some(config)) => {
                config.disk_stamp.set(stamp);
                config.persist_assigned_ids(path);
                return config;
            }
            Err(problem) => problem,
        };

        let config = Self::default();
        match keep_copy(path, "invalid") {
            Some(copy) => {
                report_load_problem(format!(
                    "Settings file {} {problem}, so defaults are in use. Your file was kept \
                     as {}.",
                    path.display(),
                    copy.display()
                ));
                config.disk_stamp.set(stamp);
            }
            None => {
                report_load_problem(format!(
                    "Settings file {} {problem}, and a copy of it could not be kept, so \
                     defaults are in use and nothing will be saved over it. Fix the file \
                     and relaunch.",
                    path.display()
                ));
                config.save_blocked.set(true);
            }
        }
        config
    }

    /// Reads and parses a config file. `Ok(None)` when it does not exist;
    /// `Err` is a phrase completing "Settings file X …".
    fn read_config(path: &Path) -> Result<Option<Self>, String> {
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("could not be read ({e})")),
        };
        let config: Self =
            serde_json::from_str(&content).map_err(|e| format!("is not valid ({e})"))?;
        config
            .validate_local()
            .map_err(|e| format!("is not valid ({e})"))?;
        Ok(Some(config.normalize()))
    }

    /// Whether the settings file was changed by something other than this
    /// process since it last read or wrote it — a hand edit, typically.
    ///
    /// Profiles and indicators can only be set by editing the file, so this is
    /// how the app keeps up with them: the caller swaps in the settings from an
    /// `Updated` result. An `Invalid` result suspends saving until the file is
    /// fixed, so an edit that is half-done does not get written over.
    pub fn check_disk(&self) -> DiskChange {
        self.check_disk_at(&Self::config_path())
    }

    fn check_disk_at(&self, path: &Path) -> DiskChange {
        let current = disk_stamp(path);
        if current.is_none() {
            self.save_blocked.set(false);
            self.disk_stamp.set(None);
            return DiskChange::Unchanged;
        }
        if current == self.disk_stamp.get() {
            return DiskChange::Unchanged;
        }
        match Self::read_config(path) {
            Ok(Some(config)) => {
                config.disk_stamp.set(current);
                config.persist_assigned_ids(path);
                DiskChange::Updated(Box::new(config))
            }
            Ok(None) => DiskChange::Unchanged,
            Err(problem) => {
                self.disk_stamp.set(current);
                self.save_blocked.set(true);
                DiskChange::Invalid(format!(
                    "Settings file {} {problem}. Changes made in the app will not be saved \
                     until it is fixed.",
                    path.display()
                ))
            }
        }
    }

    pub fn save(&self) {
        self.save_to(&Self::config_path());
    }

    /// Like [`Self::save`], and says whether the settings reached the disk.
    pub fn validate_local(&self) -> Result<(), String> {
        self.local_defaults.validate()?;
        for profile in &self.profiles {
            self.local_defaults.launch(&profile.local)?;
        }
        Ok(())
    }

    pub fn save_checked(&self) -> bool {
        self.save_to(&Self::config_path())
    }

    /// Serializes and writes the config to an explicit path, logging on failure. Returns whether
    /// the file was written.
    ///
    /// The write goes to a sibling temporary file which is then renamed over the
    /// target. Rename within a directory is atomic on Linux, so an interrupted
    /// save leaves either the previous config or the new one — never the
    /// half-written file a plain `fs::write` would produce.
    fn save_to(&self, path: &Path) -> bool {
        if let Err(why) = self.validate_local() {
            warn!("Not saving invalid Local settings: {why}");
            return false;
        }
        if self.save_blocked.get() {
            warn!(
                "Not saving settings to {}: the file there is unusable and has no other copy",
                path.display()
            );
            return false;
        }
        let content = match serde_json::to_string_pretty(self) {
            Ok(content) => content,
            Err(e) => {
                warn!("Failed to serialize config: {}", e);
                return false;
            }
        };

        let on_disk = disk_stamp(path);
        if on_disk.is_some() && on_disk != self.disk_stamp.get() {
            let Some(copy) = keep_copy(path, "external") else {
                if self.refused_stamp.replace(on_disk) != on_disk {
                    report_load_problem(format!(
                        "Settings file {} was changed outside Agent Terminal and a copy of that \
                         version could not be kept, so your change was not saved over it.",
                        path.display()
                    ));
                }
                return false;
            };
            warn!(
                "{} was changed outside Agent Terminal; that version was kept as {}",
                path.display(),
                copy.display()
            );
        }

        if let Err(e) = Self::replace_atomically(path, content.as_bytes()) {
            warn!(
                "Failed to replace config at {}: {}; settings not saved",
                path.display(),
                e
            );
            return false;
        }
        self.disk_stamp.set(disk_stamp(path));
        true
    }

    /// Replaces `path` through the one shared atomic writer: a uniquely named `0600` sibling,
    /// `sync_all`, then a rename, so a crash leaves the old file or the new one, never a
    /// half-written one. `0600` is deliberate for the user's config (it can name env files and
    /// commands).
    fn replace_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        agent_kit::fsutil::write_private_atomic(path, bytes)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_settings_round_trip_and_profile_copy_keeps_overrides() {
        let mut config = TerminalConfig::default();
        let id = config.add_local_server(agent_core::provider::ProviderKind::Ollama);
        let profile = config.profiles.iter_mut().find(|p| p.id == id).unwrap();
        profile.local.budget = Some(agent_core::local_context::ContextBudget {
            context_tokens: 65536,
            ..Default::default()
        });
        let copy = profile.duplicate("Copy");
        assert_eq!(copy.local, profile.local);
        assert_ne!(copy.id, profile.id);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(config.save_to(&path));
        let loaded = TerminalConfig::read_config(&path).unwrap().unwrap();
        assert_eq!(
            loaded.profile_by_id(&id).unwrap().local,
            config.profile_by_id(&id).unwrap().local
        );
        config
            .profiles
            .iter_mut()
            .find(|p| p.id == id)
            .unwrap()
            .local
            .mcp_server_ids
            .push("unresolved".into());
        let before = std::fs::read(&path).unwrap();
        assert!(!config.save_to(&path));
        assert_eq!(before, std::fs::read(&path).unwrap());
    }
    use super::*;
    use std::io::Write;

    #[test]
    fn an_external_change_that_cannot_be_copied_is_not_saved_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = TerminalConfig::default();
        assert!(cfg.save_to(&path));
        std::fs::write(&path, "edited by hand").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            return;
        }
        let _ = take_load_problem();

        let saved = cfg.save_to(&path);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!saved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited by hand");
        assert!(take_load_problem().is_some_and(|p| p.contains("not saved")));

        let locked = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(&path, locked.clone()).unwrap();
        assert!(!cfg.save_to(&path));
        assert_eq!(take_load_problem(), None);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "edited by hand again").unwrap();
        std::fs::set_permissions(&path, locked).unwrap();
        assert!(!cfg.save_to(&path));
        assert!(take_load_problem().is_some());
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = TerminalConfig {
            scrollback_lines: 500,
            font_scale: 1.5,
            cli_client: CliClient::Claude,
            starting_directory: "/tmp/project".to_string(),
            theme: ThemeChoice::Dracula,
            profiles: default_profiles(),
            default_profile: Some("Claude".to_string()),
            ..Default::default()
        };
        cfg.save_to(&path);

        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.scrollback_lines, cfg.scrollback_lines);
        assert_eq!(loaded.font_scale, cfg.font_scale);
        assert_eq!(loaded.cli_client, cfg.cli_client);
        assert_eq!(loaded.starting_directory, cfg.starting_directory);
        assert_eq!(loaded.theme, cfg.theme);
    }

    #[test]
    fn saved_prompts_round_trip_and_older_files_load_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, br#"{"theme":"dracula"}"#).unwrap();
        let cfg = TerminalConfig::load_from(&path);
        assert!(cfg.saved_prompts.is_empty());
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(!text.contains("saved_prompts"), "{text}");

        let mut cfg = TerminalConfig::default();
        cfg.saved_prompts.extend([
            agent_core::saved_prompts::SavedPrompt {
                id: "a1".into(),
                name: "review".into(),
                body: "Review {file} for races".into(),
                folder: None,
            },
            agent_core::saved_prompts::SavedPrompt {
                id: String::new(),
                name: "model".into(),
                body: "A built-in's name: kept in the file, never offered".into(),
                folder: Some("~/work".into()),
            },
        ]);
        assert!(cfg.save_to(&path));
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.saved_prompts, cfg.saved_prompts);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"saved_prompts\""), "{text}");
    }

    #[test]
    fn saved_prompt_edits_save_only_what_is_valid_and_keep_invalid_entries() {
        use agent_core::saved_prompts::SavedPrompt;
        let prompt = |name: &str, body: &str, folder: Option<&str>| SavedPrompt {
            id: String::new(),
            name: name.into(),
            body: body.into(),
            folder: folder.map(str::to_owned),
        };
        let mut cfg = TerminalConfig::default();
        cfg.saved_prompts
            .push(prompt("model", "a built-in's name", None));

        assert!(cfg.add_saved_prompt(prompt("help", "x", None)).is_err());
        assert!(cfg
            .add_saved_prompt(prompt("review", " \n ", None))
            .is_err());
        assert!(cfg
            .add_saved_prompt(prompt("review", "x", Some("relative")))
            .is_err());
        assert_eq!(cfg.saved_prompts.len(), 1, "a refusal adds nothing");
        cfg.add_saved_prompt(prompt(" review ", "Review {file}\n", Some("  ")))
            .unwrap();
        let added = &cfg.saved_prompts[1];
        assert_eq!(added.name, "review");
        assert_eq!(added.body, "Review {file}\n", "the text is kept exactly");
        assert_eq!(added.folder, None, "a blank folder is every folder");
        assert!(added.id.starts_with("s-"));
        assert!(cfg.add_saved_prompt(prompt("REVIEW", "y", None)).is_err());
        cfg.add_saved_prompt(prompt("review", "here", Some("/w/app")))
            .unwrap();

        cfg.add_saved_prompt(prompt("tidy", "t", None)).unwrap();

        assert!(cfg.set_saved_prompt_name(1, "TIDY").is_err());
        assert_eq!(cfg.saved_prompts[1].name, "review");
        assert!(cfg.set_saved_prompt_name(1, "new").is_err());
        assert_eq!(cfg.set_saved_prompt_name(1, "review"), Ok(false));
        assert_eq!(cfg.set_saved_prompt_name(2, "local"), Ok(true));
        assert_eq!(cfg.saved_prompts[2].name, "local");
        assert!(cfg.set_saved_prompt_body(1, "   ").is_err());
        assert_eq!(cfg.set_saved_prompt_body(1, "  two\nlines "), Ok(true));
        assert_eq!(cfg.saved_prompts[1].body, "  two\nlines ");
        assert!(cfg.set_saved_prompt_folder(1, "rel/dir").is_err());
        assert_eq!(cfg.set_saved_prompt_folder(1, "~/work"), Ok(true));
        assert_eq!(cfg.saved_prompts[1].folder.as_deref(), Some("~/work"));
        assert_eq!(cfg.set_saved_prompt_folder(1, " "), Ok(true));
        assert_eq!(cfg.saved_prompts[1].folder, None);
        cfg.add_saved_prompt(prompt("local", "global one", None))
            .unwrap();
        assert!(cfg.set_saved_prompt_folder(2, "").is_err(), "taken there");
        assert!(cfg.set_saved_prompt_name(99, "x").is_err());

        let at = cfg.duplicate_saved_prompt(1).unwrap();
        assert_eq!(at, 2);
        assert_eq!(cfg.saved_prompts[2].name, "review-copy");
        assert_eq!(cfg.saved_prompts[2].body, cfg.saved_prompts[1].body);
        assert_ne!(cfg.saved_prompts[2].id, cfg.saved_prompts[1].id);

        let removed = cfg.remove_saved_prompt(0).unwrap();
        assert_eq!(removed.name, "model");
        cfg.restore_saved_prompt(0, removed.clone()).unwrap();
        assert_eq!(cfg.saved_prompts[0], removed);
        assert!(cfg.remove_saved_prompt(99).is_none());

        let at = cfg
            .saved_prompts
            .iter()
            .position(|p| p.name == "tidy")
            .unwrap();
        let tidy = cfg.remove_saved_prompt(at).unwrap();
        cfg.add_saved_prompt(prompt("Tidy", "the new one", None))
            .unwrap();
        let before = cfg.saved_prompts.clone();
        let refused = cfg.restore_saved_prompt(0, tidy.clone());
        assert!(refused.is_err_and(|why| why.contains("already")));
        assert_eq!(cfg.saved_prompts, before, "a refused undo changes nothing");
        let mut full = TerminalConfig {
            saved_prompts: (0..agent_core::saved_prompts::MAX_PROMPTS)
                .map(|i| prompt(&format!("p{i}"), "x", None))
                .collect(),
            ..TerminalConfig::default()
        };
        assert!(full.restore_saved_prompt(0, tidy).is_err());
        assert_eq!(
            full.saved_prompts.len(),
            agent_core::saved_prompts::MAX_PROMPTS
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(cfg.save_to(&path));
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.saved_prompts, cfg.saved_prompts);
        assert_eq!(loaded.saved_prompts[0].name, "model");
    }

    #[test]
    fn remote_hosts_default_empty_and_round_trip() {
        assert!(TerminalConfig::default().remote_hosts.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, br#"{"theme":"dracula"}"#).unwrap();
        assert!(TerminalConfig::load_from(&path).remote_hosts.is_empty());

        let mut cfg = TerminalConfig::default();
        cfg.add_remote_host("gpu.example.com", "GPU box").unwrap();
        cfg.add_remote_host("me@192.0.2.7", "").unwrap();
        assert!(cfg.save_to(&path));
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.remote_hosts, cfg.remote_hosts);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"remote_hosts\""), "{text}");
    }

    #[test]
    fn a_hand_edited_invalid_or_repeated_remote_host_is_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            br#"{"remote_hosts":[{"alias":"-oProxyCommand=x"},{"alias":"box","label":"A"},{"alias":"box","label":"B"},{"alias":"b c"}]}"#,
        )
        .unwrap();
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(
            loaded.remote_hosts,
            vec![agent_core::remote::RemoteHost::new("box", "A").unwrap()]
        );
    }

    /// What the Remote Machines group saves: only valid, unlisted aliases and valid labels, and
    /// a refusal leaves the list as it was.
    #[test]
    fn remote_machine_settings_save_only_valid_aliases() {
        let mut cfg = TerminalConfig::default();
        for bad in ["", "-v", "box;id", "a b", "$(id)"] {
            assert!(cfg.add_remote_host(bad, "").is_err(), "{bad:?}");
        }
        assert!(cfg.remote_hosts.is_empty());
        cfg.add_remote_host(" box ", "").unwrap();
        assert_eq!(cfg.remote_hosts[0].alias, "box");
        assert!(cfg.add_remote_host("box", "again").is_err());
        cfg.add_remote_host("other", "").unwrap();

        assert!(cfg.set_remote_alias(0, "-oX=y").is_err());
        assert!(cfg.set_remote_alias(0, "other").is_err());
        assert!(cfg.set_remote_alias(9, "fine").is_err());
        assert_eq!(cfg.remote_hosts[0].alias, "box");
        assert_eq!(cfg.set_remote_alias(0, "box"), Ok(false));
        assert_eq!(cfg.set_remote_alias(0, "box2"), Ok(true));
        assert_eq!(cfg.remote_hosts[0].alias, "box2");

        assert!(cfg.set_remote_label(0, "bad\u{1b}[2J").is_err());
        assert_eq!(cfg.remote_hosts[0].label, "");
        assert_eq!(cfg.set_remote_label(0, " Build box "), Ok(true));
        assert_eq!(cfg.remote_hosts[0].display_name(), "Build box");
        assert!(cfg.remote_hosts.iter().all(|h| h.is_valid()));
    }

    #[test]
    fn permission_sources_default_empty_and_round_trip() {
        assert!(TerminalConfig::default().permission_sources.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, br#"{"theme":"dracula"}"#).unwrap();
        assert!(TerminalConfig::load_from(&path)
            .permission_sources
            .is_empty());

        let cfg = TerminalConfig {
            permission_sources: vec!["/srv/a/permissions.toml".to_owned(), "~/b.toml".to_owned()],
            ..Default::default()
        };
        cfg.save_to(&path);
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.permission_sources, cfg.permission_sources);
        let paths = loaded.permission_source_paths();
        assert_eq!(paths[0], PathBuf::from("/srv/a/permissions.toml"));
        assert!(
            paths[1].is_absolute() && paths[1].ends_with("b.toml"),
            "{paths:?}"
        );
    }

    #[test]
    fn permission_sources_are_validated_inline() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("permissions.toml");
        std::fs::write(&file, "").unwrap();
        let f = file.to_string_lossy().into_owned();
        assert_eq!(parse_permission_sources("").unwrap(), Vec::<String>::new());
        assert_eq!(parse_permission_sources(&f).unwrap(), vec![f.clone()]);
        assert_eq!(
            parse_permission_sources(&format!(" {f} : {f} ")).unwrap(),
            vec![f.clone()],
            "blanks and duplicates fold"
        );
        assert!(parse_permission_sources("relative/permissions.toml")
            .unwrap_err()
            .contains("absolute"));
        let missing = dir.path().join("nope.toml");
        assert!(
            parse_permission_sources(&format!("{f}:{}", missing.display()))
                .unwrap_err()
                .contains("nope.toml")
        );
        assert!(parse_permission_sources(&dir.path().to_string_lossy())
            .unwrap_err()
            .contains("existing file"));
    }

    /// No project's config path is baked into the binary.
    #[test]
    fn no_agent_config_path_is_hard_coded() {
        fn scan(dir: &Path, hits: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if path
                        .file_name()
                        .is_some_and(|n| n == "tests" || n == "fixtures")
                    {
                        continue;
                    }
                    scan(&path, hits);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let code = text.split("#[cfg(test)]\nmod ").next().unwrap_or("");
                    if code.contains(concat!("agent", "-config")) {
                        hits.push(path.display().to_string());
                    }
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut hits = Vec::new();
        scan(&root.join("src"), &mut hits);
        scan(&root.join("crates"), &mut hits);
        assert!(hits.is_empty(), "hard-coded agent-config path in {hits:?}");
    }

    #[test]
    fn missing_file_yields_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.json");
        assert_eq!(
            TerminalConfig::load_from(&path).cli_client,
            CliClient::default()
        );
    }

    #[test]
    fn all_lists_every_client_in_dropdown_order() {
        fn expected_index(client: CliClient) -> usize {
            match client {
                CliClient::Auto => 0,
                CliClient::Gemini => 1,
                CliClient::Agy => 2,
                CliClient::Claude => 3,
            }
        }

        assert_eq!(CliClient::ALL.len(), 4);
        for client in CliClient::ALL {
            let index = expected_index(client);
            assert_eq!(CliClient::ALL[index], client);
            assert_eq!(
                CliClient::ALL.iter().position(|c| *c == client),
                Some(index),
                "{client} is not at its expected position in ALL"
            );
        }
    }

    #[test]
    fn all_lists_every_theme_in_dropdown_order() {
        fn expected_index(theme: ThemeChoice) -> usize {
            match theme {
                ThemeChoice::System => 0,
                ThemeChoice::AgentTerminal => 1,
                ThemeChoice::Dracula => 2,
                ThemeChoice::Nord => 3,
                ThemeChoice::GruvboxDark => 4,
                ThemeChoice::SolarizedDark => 5,
                ThemeChoice::OneDark => 6,
                ThemeChoice::Monokai => 7,
                ThemeChoice::AgentTerminalLight => 8,
                ThemeChoice::SolarizedLight => 9,
                ThemeChoice::GruvboxLight => 10,
                ThemeChoice::OneLight => 11,
                ThemeChoice::GithubLight => 12,
                ThemeChoice::Automatic => 13,
            }
        }

        assert_eq!(ThemeChoice::ALL.len(), 14);
        for theme in ThemeChoice::ALL {
            let index = expected_index(theme);
            assert_eq!(ThemeChoice::ALL[index], theme);
            assert_eq!(
                ThemeChoice::ALL.iter().position(|t| *t == theme),
                Some(index),
                "{theme} is not at its expected position in ALL"
            );
        }
    }

    /// The default theme's old name (after the CLI the app first drove) still loads, and is
    /// written back under the app's own.
    #[test]
    fn the_old_theme_name_still_loads() {
        let old: ThemeChoice = serde_json::from_str("\"antigravity\"").expect("the old name");
        assert_eq!(old, ThemeChoice::AgentTerminal);
        assert_eq!(
            serde_json::to_string(&old).expect("serialises"),
            "\"agent-terminal\""
        );
    }

    /// Every variant is classified, the system theme as neither, and the new schemes load and
    /// save under their kebab-case names.
    #[test]
    fn is_light_classifies_every_variant() {
        assert_eq!(ThemeChoice::System.is_light(), None);
        assert_eq!(ThemeChoice::Automatic.is_light(), None);
        let light: Vec<ThemeChoice> = ThemeChoice::ALL
            .into_iter()
            .filter(|t| t.is_light() == Some(true))
            .collect();
        assert_eq!(
            light,
            [
                ThemeChoice::AgentTerminalLight,
                ThemeChoice::SolarizedLight,
                ThemeChoice::GruvboxLight,
                ThemeChoice::OneLight,
                ThemeChoice::GithubLight,
            ]
        );
        for dark in [
            ThemeChoice::AgentTerminal,
            ThemeChoice::Dracula,
            ThemeChoice::Nord,
            ThemeChoice::GruvboxDark,
            ThemeChoice::SolarizedDark,
            ThemeChoice::OneDark,
            ThemeChoice::Monokai,
        ] {
            assert_eq!(dark.is_light(), Some(false), "{dark}");
        }
        for (theme, name) in [
            (ThemeChoice::AgentTerminalLight, "agent-terminal-light"),
            (ThemeChoice::SolarizedLight, "solarized-light"),
            (ThemeChoice::GruvboxLight, "gruvbox-light"),
            (ThemeChoice::OneLight, "one-light"),
            (ThemeChoice::GithubLight, "github-light"),
            (ThemeChoice::Automatic, "automatic"),
        ] {
            let json = format!("\"{name}\"");
            assert_eq!(serde_json::to_string(&theme).expect("serialises"), json);
            assert_eq!(
                serde_json::from_str::<ThemeChoice>(&json).expect("loads"),
                theme
            );
        }
    }

    #[test]
    fn theme_display_names_are_unique_and_non_empty() {
        let mut names: Vec<String> = ThemeChoice::ALL.iter().map(ToString::to_string).collect();
        assert!(names.iter().all(|n| !n.trim().is_empty()));
        names.sort();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count, "duplicate theme display names");
    }

    #[test]
    fn every_theme_round_trips_through_json() {
        for theme in ThemeChoice::ALL {
            let encoded = serde_json::to_string(&theme).unwrap();
            let decoded: ThemeChoice = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, theme, "{theme} did not survive a JSON round trip");
        }
    }

    #[test]
    fn overwrites_in_place_without_leaving_a_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let mut cfg = TerminalConfig {
            scrollback_lines: 500,
            ..Default::default()
        };
        cfg.save_to(&path);
        cfg.scrollback_lines = 900;
        cfg.save_to(&path);

        assert_eq!(TerminalConfig::load_from(&path).scrollback_lines, 900);

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    /// A theme a later build added must not reset every setting: it loads as the default theme
    /// and the rest of the file is kept.
    #[test]
    fn an_unknown_theme_loads_as_the_default_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            br#"{"theme":"solarized-twilight","scrollback_lines":777}"#,
        )
        .unwrap();
        let loaded = TerminalConfig::read_config(&path)
            .expect("the file is valid")
            .expect("it exists");
        assert_eq!(loaded.theme, ThemeChoice::default());
        assert_eq!(loaded.scrollback_lines, 777);
        std::fs::write(&path, br#"{"theme":42,"scrollback_lines":778}"#).unwrap();
        let loaded = TerminalConfig::read_config(&path).unwrap().unwrap();
        assert_eq!(loaded.theme, ThemeChoice::default());
        assert_eq!(loaded.scrollback_lines, 778);
    }

    /// A file from before the Automatic pair (no `theme_light`/`theme_dark`) loads its theme as
    /// it always did, and the pair at its defaults.
    #[test]
    fn a_config_without_the_pair_loads_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (name, theme) in [
            ("nord", ThemeChoice::Nord),
            ("system", ThemeChoice::System),
            ("solarized-light", ThemeChoice::SolarizedLight),
            ("antigravity", ThemeChoice::AgentTerminal),
        ] {
            let body = format!(r#"{{"theme":"{name}","scrollback_lines":4321}}"#);
            std::fs::write(&path, body).unwrap();
            let loaded = TerminalConfig::read_config(&path).unwrap().unwrap();
            assert_eq!(loaded.theme, theme, "{name}");
            assert_eq!(loaded.theme_pair(), ThemePair::default(), "{name}");
            assert_eq!(loaded.scrollback_lines, 4321, "{name}");
        }
    }

    /// The pair round-trips, and each slot keeps only a scheme of its own polarity: a dark
    /// scheme in the light slot (or the reverse), the system theme, Automatic itself, an unknown
    /// name or a non-string falls back to that slot's default, keeping the rest of the file.
    #[test]
    fn a_pair_slot_rejects_the_wrong_polarity() {
        let cfg = TerminalConfig {
            theme: ThemeChoice::Automatic,
            theme_light: ThemeChoice::GithubLight,
            theme_dark: ThemeChoice::Nord,
            ..TerminalConfig::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""theme":"automatic""#), "{json}");
        assert!(json.contains(r#""theme_light":"github-light""#), "{json}");
        assert!(json.contains(r#""theme_dark":"nord""#), "{json}");
        let back: TerminalConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.theme, ThemeChoice::Automatic);
        assert_eq!(
            back.theme_pair(),
            ThemePair {
                light: ThemeChoice::GithubLight,
                dark: ThemeChoice::Nord
            }
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (light, dark) in [
            (r#""dracula""#, r#""one-light""#),
            (r#""system""#, r#""system""#),
            (r#""automatic""#, r#""automatic""#),
            (r#""paper-white""#, r#""midnight""#),
            ("7", "null"),
        ] {
            let body = format!(
                r#"{{"theme":"automatic","theme_light":{light},"theme_dark":{dark},"scrollback_lines":555}}"#
            );
            std::fs::write(&path, body).unwrap();
            let loaded = TerminalConfig::read_config(&path)
                .expect("the file is valid")
                .expect("it exists");
            assert_eq!(loaded.theme, ThemeChoice::Automatic);
            assert_eq!(
                loaded.theme_pair(),
                ThemePair::default(),
                "{light} / {dark}"
            );
            assert_eq!(loaded.scrollback_lines, 555);
        }
    }

    /// The pair picks the member that matches the desktop's preference.
    #[test]
    fn an_automatic_pair_follows_the_desktop() {
        let pair = ThemePair {
            light: ThemeChoice::SolarizedLight,
            dark: ThemeChoice::GruvboxDark,
        };
        assert_eq!(pair.pick(true), ThemeChoice::GruvboxDark);
        assert_eq!(pair.pick(false), ThemeChoice::SolarizedLight);
        let default = ThemePair::default();
        assert_eq!(default.pick(true), ThemeChoice::AgentTerminal);
        assert_eq!(default.pick(false), ThemeChoice::AgentTerminalLight);
        assert_eq!(default.light.is_light(), Some(true));
        assert_eq!(default.dark.is_light(), Some(false));
    }

    /// Each slot offers exactly the schemes of its polarity, in the dropdown's order, and
    /// together they are every bundled scheme.
    #[test]
    fn each_pair_slot_offers_only_its_polarity() {
        let light = ThemeChoice::pair_choices(true);
        let dark = ThemeChoice::pair_choices(false);
        assert!(light.iter().all(|t| t.is_light() == Some(true)));
        assert!(dark.iter().all(|t| t.is_light() == Some(false)));
        assert_eq!(light.len() + dark.len(), ThemeChoice::ALL.len() - 2);
        assert!(!light.contains(&ThemeChoice::System) && !dark.contains(&ThemeChoice::System));
        assert!(!light.contains(&ThemeChoice::Automatic));
        assert!(!dark.contains(&ThemeChoice::Automatic));
        assert!(light.contains(&ThemePair::default().light));
        assert!(dark.contains(&ThemePair::default().dark));
    }

    #[test]
    fn partial_file_keeps_defaults_for_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"theme":"dracula"}"#)
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.theme, ThemeChoice::Dracula);
        assert_eq!(
            loaded.scrollback_lines,
            TerminalConfig::default().scrollback_lines
        );
        assert_eq!(loaded.font_scale, TerminalConfig::default().font_scale);
    }

    /// A text scale edited into the file is held to the setting's range, on the first load and
    /// on a reload alike; 0.5 and 3 themselves are kept.
    #[test]
    fn a_hand_edited_text_scale_is_held_to_its_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (written, read) in [
            ("0.5", 0.5),
            ("3.0", 3.0),
            ("0", 0.5),
            ("0.1", 0.5),
            ("-2", 0.5),
            ("9", 3.0),
            ("1e300", 3.0),
            ("1.3", 1.3),
        ] {
            std::fs::write(&path, format!(r#"{{"font_scale":{written}}}"#)).unwrap();
            assert_eq!(
                TerminalConfig::load_from(&path).font_scale,
                read,
                "{written}"
            );
            match TerminalConfig::default().check_disk_at(&path) {
                DiskChange::Updated(reloaded) => {
                    assert_eq!(reloaded.font_scale, read, "{written} on reload")
                }
                _ => panic!("{written}: the file was not read again"),
            }
        }
    }

    #[test]
    fn config_home_prefers_xdg_over_home() {
        assert_eq!(
            TerminalConfig::config_home_from(
                Some("/xdg/config".to_string()),
                Some("/home/someone".to_string())
            ),
            PathBuf::from("/xdg/config")
        );
    }

    #[test]
    fn config_home_falls_back_to_home_when_xdg_is_unset_or_blank() {
        let expected = PathBuf::from("/home/someone/.config");
        assert_eq!(
            TerminalConfig::config_home_from(None, Some("/home/someone".to_string())),
            expected
        );
        assert_eq!(
            TerminalConfig::config_home_from(
                Some("   ".to_string()),
                Some("/home/someone".to_string())
            ),
            expected
        );
    }

    #[test]
    fn config_home_ignores_a_relative_xdg_value() {
        for relative in ["config", "./config", "../config", "~/.config"] {
            assert_eq!(
                TerminalConfig::config_home_from(
                    Some(relative.to_string()),
                    Some("/home/someone".to_string())
                ),
                PathBuf::from("/home/someone/.config"),
                "{relative}"
            );
        }
    }

    #[test]
    fn config_home_survives_a_missing_home() {
        assert_eq!(
            TerminalConfig::config_home_from(None, None),
            PathBuf::from("/.config")
        );
    }

    #[test]
    fn session_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let state = SessionState {
            tabs: vec![
                SessionTab {
                    profile: Some("Claude".to_string()),
                    dir: "/tmp/a".to_string(),
                },
                SessionTab {
                    profile: None,
                    dir: "/tmp/b".to_string(),
                },
            ],
            selected: 1,
        };
        state.save_to(&path);

        let loaded = SessionState::load_from(&path);
        assert_eq!(loaded.tabs, state.tabs);
        assert_eq!(loaded.selected, 1);
    }

    #[test]
    fn a_corrupt_session_file_starts_fresh_rather_than_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"{ this is not json")
            .unwrap();
        assert!(SessionState::load_from(&path).tabs.is_empty());
    }

    #[test]
    fn a_session_file_cannot_spawn_unbounded_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let state = SessionState {
            tabs: (0..500)
                .map(|i| SessionTab {
                    profile: None,
                    dir: format!("/tmp/{i}"),
                })
                .collect(),
            selected: 400,
        };
        state.save_to(&path);

        let loaded = SessionState::load_from(&path);
        assert_eq!(loaded.tabs.len(), SessionState::MAX_TABS);
        assert!(loaded.selected < loaded.tabs.len());
    }

    #[test]
    fn a_missing_session_file_is_an_empty_session() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SessionState::load_from(&dir.path().join("none.json"))
            .tabs
            .is_empty());
    }

    #[test]
    fn a_v1_config_keeps_its_pinned_client_as_a_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"cli_client":"claude","scrollback_lines":700}"#)
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.default_profile.as_deref(), Some("Claude"));
        assert_eq!(loaded.scrollback_lines, 700);
        assert!(loaded.profiles.iter().any(|p| p.command == "claude"));

        std::fs::write(&path, br#"{"cli_client":"gemini"}"#).unwrap();
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.default_profile, None);
        assert!(!loaded.profiles.iter().any(|p| p.command == "gemini"));
    }

    #[test]
    fn a_v1_auto_config_stays_on_auto_detection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"cli_client":"auto"}"#)
            .unwrap();
        assert_eq!(TerminalConfig::load_from(&path).default_profile, None);
    }

    #[test]
    fn a_default_profile_naming_nothing_falls_back_to_auto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(
                br#"{"default_profile":"Deleted","profiles":[{"name":"Claude","command":"claude"}]}"#,
            )
            .unwrap();
        assert_eq!(TerminalConfig::load_from(&path).default_profile, None);
    }

    #[test]
    fn custom_profiles_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = TerminalConfig {
            profiles: vec![Profile {
                id: "p-0000000000000001".to_string(),
                name: "Codex".to_string(),
                command: "codex".to_string(),
                args: vec!["--full-auto".to_string()],
                dir: Some("/tmp/project".to_string()),
                env_file: Some("/tmp/env.sh".to_string()),
                resume_args: Some(vec!["resume".to_string(), "{id}".to_string()]),
                session_format: SessionFormat::AgyHistory,
                prompt_args: Some(vec!["{prompt}".to_string()]),
                limit_markers: Some(vec!["quota".to_string()]),
                ..Profile::default()
            }],
            default_profile: Some("Codex".to_string()),
            ..Default::default()
        };
        cfg.save_to(&path);

        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.profiles, cfg.profiles);
        assert_eq!(loaded.default_profile.as_deref(), Some("Codex"));
        assert_eq!(
            loaded.selected_profile().map(|p| p.command.as_str()),
            Some("codex")
        );
    }

    #[test]
    fn an_empty_profile_list_is_repopulated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"profiles":[]}"#)
            .unwrap();
        assert!(!TerminalConfig::load_from(&path).profiles.is_empty());
    }

    #[test]
    fn profile_argv_puts_the_command_first() {
        let profile = Profile {
            name: "Claude".to_string(),
            command: "claude".to_string(),
            args: vec!["--model".to_string(), "opus".to_string()],
            ..Profile::default()
        };
        assert_eq!(profile.argv(), vec!["claude", "--model", "opus"]);
    }

    #[test]
    fn a_resume_era_profile_gains_only_the_title_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(
                br#"{"profiles":[
                    {"name":"Claude","command":"claude","resume_args":["--resume","{id}"],
                     "session_store":"~/.claude/projects"},
                    {"name":"Work","command":"claude","resume_args":["--resume","{id}"],
                     "session_store":"/srv/elsewhere"}]}"#,
            )
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(
            loaded.profiles[0].session_title.as_deref(),
            Some("/aiTitle")
        );
        assert_eq!(loaded.profiles[1].session_title, None);
    }

    #[test]
    fn a_pre_resume_claude_profile_gains_resume_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"profiles":[{"name":"Claude","command":"claude"},{"name":"Gemini","command":"gemini"}]}"#)
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert!(loaded.profiles[0].can_resume());
        assert_eq!(
            loaded.profiles[0].session_store.as_deref(),
            Some("~/.claude/projects")
        );
        assert_eq!(
            loaded.profiles[0].session_title.as_deref(),
            Some("/aiTitle")
        );
        assert!(!loaded.profiles[1].can_resume());
        assert!(!loaded.profiles[1].can_take_prompt());
    }

    #[test]
    fn quota_notifications_are_on_for_a_config_that_predates_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"notify_on_bell":false}"#)
            .unwrap();
        let loaded = TerminalConfig::load_from(&path);
        assert!(loaded.notify_on_quota);
        assert!(!loaded.notify_on_bell);
    }

    #[test]
    fn screen_reader_announcements_are_on_for_an_older_config_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"notify_on_bell":false}"#).unwrap();
        assert!(TerminalConfig::load_from(&path).announce_events);
        let cfg = TerminalConfig {
            announce_events: false,
            ..Default::default()
        };
        cfg.save_to(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""announce_events": false"#), "{text}");
        assert!(!TerminalConfig::load_from(&path).announce_events);
    }

    #[test]
    fn the_model_tag_file_defaults_to_the_config_dir_and_round_trips_when_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"notify_on_bell":false}"#)
            .unwrap();
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.model_tags_path, None);
        let cfg_dir = Path::new("/cfg/agent-terminal");
        assert_eq!(
            TerminalConfig::model_tags_file_in(None, cfg_dir),
            cfg_dir.join("model-tags.json")
        );
        assert_eq!(
            TerminalConfig::model_tags_file_in(Some("  "), cfg_dir),
            cfg_dir.join("model-tags.json"),
            "blank is unset"
        );
        assert_eq!(
            TerminalConfig::model_tags_file_in(Some("/etc/tags.json"), cfg_dir),
            PathBuf::from("/etc/tags.json")
        );
        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(
                TerminalConfig::model_tags_file_in(Some("~/t.json"), cfg_dir),
                Path::new(&home).join("t.json")
            );
        }
        let unset = serde_json::to_value(&loaded).unwrap();
        assert!(unset.get("model_tags_path").is_none());
        let mut set = loaded;
        set.model_tags_path = Some("~/tags.json".into());
        let text = serde_json::to_string(&set).unwrap();
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            TerminalConfig::load_from(&path).model_tags_path.as_deref(),
            Some("~/tags.json")
        );
    }

    #[test]
    fn the_user_tag_file_sits_beside_the_shared_one_and_round_trips_when_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"notify_on_bell":false}"#).unwrap();
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.user_model_tags_path, None, "an older config");
        let cfg_dir = Path::new("/cfg/agent-terminal");
        assert_eq!(
            TerminalConfig::user_model_tags_file_in(None, cfg_dir),
            cfg_dir.join("model-tags.user.json")
        );
        assert_eq!(
            TerminalConfig::user_model_tags_file_in(Some(" "), cfg_dir),
            cfg_dir.join("model-tags.user.json")
        );
        assert_eq!(
            TerminalConfig::user_model_tags_file_in(Some("/etc/mine.json"), cfg_dir),
            PathBuf::from("/etc/mine.json")
        );
        let unset = serde_json::to_value(&loaded).unwrap();
        assert!(unset.get("user_model_tags_path").is_none());
        let mut set = loaded;
        set.user_model_tags_path = Some("~/mine.json".into());
        std::fs::write(&path, serde_json::to_string(&set).unwrap()).unwrap();
        assert_eq!(
            TerminalConfig::load_from(&path)
                .user_model_tags_path
                .as_deref(),
            Some("~/mine.json")
        );
    }

    /// `free_to_run`: absent in older files, not written until set, and the default follows the
    /// server's kind; a vendor profile is metered whatever it says.
    #[test]
    fn a_profiles_cost_follows_its_say_then_its_servers_kind() {
        use agent_core::adapter::Driver;
        use agent_core::provider::{ModelProvider, ProviderKind};
        let old: Profile = serde_json::from_str(r#"{"name": "Old", "command": "claude"}"#).unwrap();
        assert_eq!(old.free_to_run, None, "a profile from before the field");
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("free_to_run")
            .is_none());

        let on = |kind, free: Option<bool>| Profile {
            provider: Some(ModelProvider::new(kind)),
            free_to_run: free,
            ..Profile::default()
        };
        assert!(profile_is_free(
            &on(ProviderKind::Ollama, None),
            Driver::Local
        ));
        assert!(profile_is_free(
            &on(ProviderKind::LmStudio, None),
            Driver::Claude
        ));
        assert!(!profile_is_free(
            &on(ProviderKind::LiteLlm, None),
            Driver::Local
        ));
        assert!(profile_is_free(
            &on(ProviderKind::LiteLlm, Some(true)),
            Driver::Local
        ));
        assert!(!profile_is_free(
            &on(ProviderKind::Ollama, Some(false)),
            Driver::Local
        ));
        let vendor = Profile {
            free_to_run: Some(true),
            ..Profile::default()
        };
        assert!(!profile_is_free(&vendor, Driver::Claude));
        assert!(!profile_is_free(&Profile::default(), Driver::Codex));
        assert!(profile_is_free(&Profile::default(), Driver::Local));

        let ollama = on(ProviderKind::Ollama, None);
        assert_eq!(free_to_run_choice(&ollama, Driver::Local, true), None);
        assert_eq!(
            free_to_run_choice(&ollama, Driver::Local, false),
            Some(false)
        );
        let gateway = on(ProviderKind::LiteLlm, None);
        assert_eq!(free_to_run_choice(&gateway, Driver::Local, false), None);
        assert_eq!(
            free_to_run_choice(&gateway, Driver::Local, true),
            Some(true)
        );

        let set = on(ProviderKind::LiteLlm, Some(true));
        let text = serde_json::to_string(&set).unwrap();
        assert!(text.contains(r#""free_to_run":true"#));
        let back: Profile = serde_json::from_str(&text).unwrap();
        assert_eq!(back.free_to_run, Some(true));
        assert_eq!(back.duplicate("Copy").free_to_run, Some(true));
    }

    /// `headroom_probe`: absent in older files and not written until set; a set one survives a
    /// save and a load (its time limit defaulted when the file names none), and a config file
    /// holding one loads whole.
    #[test]
    fn a_servers_headroom_probe_is_optional_and_round_trips() {
        use agent_core::headroom_probe::{HeadroomProbe, DEFAULT_TIMEOUT_S};
        let old: Profile =
            serde_json::from_str(r#"{"name": "Old", "command": "ollama", "driver": "local"}"#)
                .unwrap();
        assert_eq!(old.headroom_probe, None, "a profile from before the field");
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("headroom_probe")
            .is_none());

        let probed: Profile = serde_json::from_str(
            r#"{"name": "Server", "command": "", "driver": "local",
                "headroom_probe": {"argv": ["probe-free", "--mib"], "low_below": 4096}}"#,
        )
        .unwrap();
        let probe = probed.headroom_probe.clone().expect("read");
        assert_eq!(probe.argv, ["probe-free", "--mib"]);
        assert_eq!(probe.low_below, 4096.0);
        assert_eq!(probe.timeout_s, DEFAULT_TIMEOUT_S);
        let text = serde_json::to_string(&probed).unwrap();
        let back: Profile = serde_json::from_str(&text).unwrap();
        assert_eq!(back.headroom_probe, Some(probe.clone()));
        assert_eq!(back.duplicate("Copy").headroom_probe, Some(probe));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = TerminalConfig {
            profiles: vec![Profile {
                headroom_probe: Some(HeadroomProbe {
                    argv: vec!["probe-free".into()],
                    low_below: 2.5,
                    timeout_s: 9,
                }),
                ..Profile::default()
            }],
            ..TerminalConfig::default()
        };
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let loaded = TerminalConfig::load_from(&path);
        let saved = loaded
            .profiles
            .iter()
            .find_map(|p| p.headroom_probe.clone())
            .expect("kept through a load");
        assert_eq!(saved.low_below, 2.5);
        assert_eq!(saved.timeout_s, 9);
    }

    #[test]
    fn child_mcp_servers_default_empty_round_trip_and_survive_duplicate() {
        use agent_core::delegation::launch::ChildMcpServer;
        let old: Profile =
            serde_json::from_str(r#"{"name": "Claude", "command": "claude"}"#).unwrap();
        assert!(old.child_mcp_servers.is_empty());
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("child_mcp_servers")
            .is_none());

        let granted: Profile = serde_json::from_str(
            r#"{"name": "Claude", "command": "claude",
                "child_mcp_servers": [{
                    "name": "discussion",
                    "command": "/usr/local/bin/example-mcp",
                    "args": ["--stdio"],
                    "tools": ["list_topics", "post_message"]
                }]}"#,
        )
        .unwrap();
        let expected = vec![ChildMcpServer {
            name: "discussion".into(),
            command: "/usr/local/bin/example-mcp".into(),
            args: vec!["--stdio".into()],
            tools: vec!["list_topics".into(), "post_message".into()],
        }];
        assert_eq!(granted.child_mcp_servers, expected);
        assert_eq!(granted.duplicate("Copy").child_mcp_servers, expected);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = TerminalConfig {
            profiles: vec![granted],
            ..TerminalConfig::default()
        };
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.profiles[0].child_mcp_servers, expected);
    }

    #[test]
    fn share_mcp_with_workers_defaults_on_round_trips_off_and_survives_duplicate() {
        assert!(Profile::default().share_mcp_with_workers);
        let old: Profile =
            serde_json::from_str(r#"{"name": "Claude", "command": "claude"}"#).unwrap();
        assert!(old.share_mcp_with_workers);
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("share_mcp_with_workers")
            .is_none());

        let mut opted_out = old.clone();
        opted_out.share_mcp_with_workers = false;
        assert!(!opted_out.duplicate("Copy").share_mcp_with_workers);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = TerminalConfig {
            profiles: vec![opted_out],
            ..TerminalConfig::default()
        };
        config.save_to(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"share_mcp_with_workers\": false"), "{text}");
        let loaded = TerminalConfig::load_from(&path);
        assert!(!loaded.profiles[0].share_mcp_with_workers);
    }

    #[test]
    fn the_startup_update_check_is_on_unless_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"notify_on_bell":false}"#)
            .unwrap();
        assert!(TerminalConfig::load_from(&path).check_updates_on_startup);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"check_updates_on_startup":false}"#)
            .unwrap();
        assert!(!TerminalConfig::load_from(&path).check_updates_on_startup);
    }

    #[test]
    fn continuing_after_a_usage_limit_is_on_unless_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"notify_on_bell":false}"#)
            .unwrap();
        assert!(TerminalConfig::load_from(&path).continue_after_limit);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"continue_after_limit":false}"#)
            .unwrap();
        assert!(!TerminalConfig::load_from(&path).continue_after_limit);
    }

    /// The spending warning is off until turned on, round-trips its amounts, and an amount a
    /// hand-edited file holds that Settings would refuse warns of nothing.
    #[test]
    fn spending_warnings_are_off_by_default_and_round_trip() {
        use agent_core::spend::Budget;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"notify_on_bell":false}"#)
            .unwrap();
        let loaded = TerminalConfig::load_from(&path);
        assert!(!loaded.spend_warn_enabled);
        assert_eq!(loaded.spend_budget(), Budget::default());

        let mut config = TerminalConfig {
            spend_warn_enabled: true,
            spend_warn_daily: Some(5.0),
            spend_warn_monthly: Some(120.5),
            ..TerminalConfig::default()
        };
        assert!(config.save_to(&path), "saved");
        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(
            loaded.spend_budget(),
            Budget {
                daily: Some(5.0),
                monthly: Some(120.5)
            }
        );
        config.spend_warn_daily = Some(-3.0);
        assert_eq!(config.spend_budget().daily, None);
        config.spend_warn_enabled = false;
        assert_eq!(config.spend_budget(), Budget::default());
    }

    #[test]
    fn context_warning_keeps_only_an_offered_choice() {
        use agent_core::context_meter::ContextWarning;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let load = |body: &str| {
            std::fs::write(&path, body).unwrap();
            TerminalConfig::load_from(&path)
        };
        assert_eq!(
            load(r#"{"notify_on_bell":false}"#).context_warning,
            ContextWarning::At75
        );
        for (stored, chosen) in [
            ("0", ContextWarning::Off),
            ("60", ContextWarning::At60),
            ("75", ContextWarning::At75),
            ("90", ContextWarning::At90),
        ] {
            let config = load(&format!(r#"{{"context_warning":{stored}}}"#));
            assert_eq!(config.context_warning, chosen, "{stored}");
        }
        for bad in ["42", "100", "300", "-5", "7.5", "\"75\"", "null", "true"] {
            let config = load(&format!(
                r#"{{"context_warning":{bad},"continue_after_limit":false}}"#
            ));
            assert_eq!(config.context_warning, ContextWarning::At75, "{bad}");
            assert!(!config.continue_after_limit, "{bad} reset the file");
        }
        let config = TerminalConfig {
            context_warning: ContextWarning::At90,
            ..TerminalConfig::default()
        };
        assert!(config.save_to(&path));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""context_warning": 90"#), "{text}");
        assert_eq!(
            TerminalConfig::load_from(&path).context_warning,
            ContextWarning::At90
        );
    }

    #[test]
    fn session_restore_is_off_unless_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"notify_on_bell":false}"#)
            .unwrap();
        assert!(!TerminalConfig::load_from(&path).restore_session);

        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"restore_session":true}"#)
            .unwrap();
        assert!(TerminalConfig::load_from(&path).restore_session);
    }

    #[test]
    fn checkpoints_are_on_unless_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"notify_on_bell":false}"#)
            .unwrap();
        assert!(TerminalConfig::load_from(&path).checkpoints);

        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"checkpoints":false}"#)
            .unwrap();
        assert!(!TerminalConfig::load_from(&path).checkpoints);
    }

    #[test]
    fn turn_command_loads_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"turn_command":["example-session-hook","--session","{id}"]}"#)
            .unwrap();
        let config = TerminalConfig::load_from(&path);
        assert_eq!(
            config.turn_command,
            Some(vec![
                "example-session-hook".to_string(),
                "--session".to_string(),
                "{id}".to_string()
            ])
        );
    }

    #[test]
    fn a_config_from_before_the_diff_tool_loads_without_one_and_one_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"checkpoints":true,"theme":"dracula","default_agent":"claude"}"#)
            .unwrap();
        let old = TerminalConfig::load_from(&path);
        assert_eq!(old.diff_tool, None);
        assert!(old.checkpoints, "the rest of the file still loads");

        old.save_to(&path);
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("diff_tool"));

        let mut config = TerminalConfig::load_from(&path);
        config.diff_tool = Some(DiffTool {
            name: "Meld".into(),
            argv: vec!["meld".into(), "{old}".into(), "{new}".into()],
        });
        config.save_to(&path);
        let back = TerminalConfig::load_from(&path);
        assert_eq!(back.diff_tool, config.diff_tool);
    }

    #[test]
    fn a_config_without_an_editor_loads_and_one_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"checkpoints":true,"theme":"dracula","default_agent":"claude"}"#)
            .unwrap();
        let old = TerminalConfig::load_from(&path);
        assert_eq!(old.editor, None);
        assert!(old.checkpoints, "the rest of the file still loads");
        old.save_to(&path);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("editor"));

        let mut config = TerminalConfig::load_from(&path);
        config.editor = Some(EditorTool {
            name: "Zed".into(),
            argv: vec!["zed".into(), "{file}:{line}:{column}".into()],
            terminal: false,
        });
        config.save_to(&path);
        let back = TerminalConfig::load_from(&path);
        assert_eq!(back.editor, config.editor);

        std::fs::write(
            &path,
            br#"{"editor":{"name":"Zed","argv":["zed","{file}"]}}"#,
        )
        .unwrap();
        let hand = TerminalConfig::load_from(&path);
        assert_eq!(hand.editor.map(|e| e.terminal), Some(false));
    }

    #[test]
    fn indicators_load_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"indicators":[{"label":"LiteLLM","icon_ok":"at-network-server-symbolic","source":{"type":"command","argv":["example-status-check","--indicator"],"timeout_secs":3}}]}"#)
            .unwrap();
        let config = TerminalConfig::load_from(&path);
        assert_eq!(config.indicators.len(), 1);
        assert_eq!(config.indicators[0].label, "LiteLLM");
        assert_eq!(config.indicators[0].icon_ok, "at-network-server-symbolic");
    }

    #[test]
    fn indicators_accept_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"indicators":[{"name":"LiteLLM","icon":"at-network-server-symbolic","source":{"type":"command","argv":["example-status-check","--indicator"],"timeout_secs":3}}]}"#)
            .unwrap();
        let config = TerminalConfig::load_from(&path);
        assert_eq!(config.indicators.len(), 1);
        assert_eq!(config.indicators[0].label, "LiteLLM");
        assert_eq!(config.indicators[0].icon_ok, "at-network-server-symbolic");
    }

    #[test]
    fn a_pre_handoff_agy_profile_gains_resume_and_handoff_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"profiles":[{"name":"Agy","command":"agy"}]}"#)
            .unwrap();

        let agy = &TerminalConfig::load_from(&path).profiles[0];
        assert_eq!(
            agy.resume_args.as_deref(),
            Some(&["--conversation".to_string(), "{id}".to_string()][..])
        );
        assert_eq!(agy.session_format, SessionFormat::AgyHistory);
        assert_eq!(agy.session_title, None);
        assert!(agy.can_take_prompt());
        assert!(!agy.can_pin_session_id());
    }

    #[test]
    fn a_pre_resume_codex_profile_gains_resume_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"profiles":[{"name":"Codex","command":"codex"}]}"#)
            .unwrap();

        let codex = &TerminalConfig::load_from(&path).profiles[0];
        assert_eq!(
            codex.resume_args.as_deref(),
            Some(&["app-server".to_string()][..])
        );
        assert_eq!(codex.session_store.as_deref(), Some("~/.codex/sessions"));
        assert_eq!(codex.session_format, SessionFormat::Jsonl);
        assert_eq!(codex.session_title, None);
        assert!(codex.can_take_prompt());
        assert!(!codex.can_pin_session_id());
    }

    #[test]
    fn a_resume_era_claude_profile_gains_handoff_settings_but_keeps_opt_outs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(
                br#"{"profiles":[
                    {"name":"Claude","command":"claude","resume_args":["--resume","{id}"],
                     "session_store":"~/.claude/projects"},
                    {"name":"Quiet","command":"claude","prompt_args":[],"session_id_args":[]}]}"#,
            )
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert!(loaded.profiles[0].can_pin_session_id());
        assert!(loaded.profiles[0].can_take_prompt());
        assert_eq!(loaded.profiles[0].session_format, SessionFormat::Jsonl);
        assert!(!loaded.profiles[1].can_pin_session_id());
        assert!(!loaded.profiles[1].can_take_prompt());
    }

    #[test]
    fn an_explicit_resume_opt_out_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"profiles":[{"name":"Claude","command":"claude","resume_args":[]}]}"#)
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert!(!loaded.profiles[0].can_resume());
        assert!(loaded.profiles[0].session_store.is_none());
    }

    #[test]
    fn adopts_a_pre_rename_config_without_destroying_it() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("antigravity-terminal.json");
        let current = dir.path().join("agent-terminal.json");

        let original = TerminalConfig {
            scrollback_lines: 4242,
            theme: ThemeChoice::Nord,
            ..Default::default()
        };
        original.save_to(&legacy);

        let migrated = TerminalConfig::load_or_migrate(&current, &legacy);
        assert_eq!(migrated.scrollback_lines, 4242);
        assert_eq!(migrated.theme, ThemeChoice::Nord);

        assert!(current.exists(), "migration did not write the new config");
        assert_eq!(TerminalConfig::load_from(&current).scrollback_lines, 4242);

        assert!(legacy.exists(), "migration must not delete the old config");
    }

    #[test]
    fn migration_does_not_clobber_an_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("antigravity-terminal.json");
        let current = dir.path().join("agent-terminal.json");

        TerminalConfig {
            scrollback_lines: 100,
            ..Default::default()
        }
        .save_to(&legacy);
        TerminalConfig {
            scrollback_lines: 900,
            ..Default::default()
        }
        .save_to(&current);

        assert_eq!(
            TerminalConfig::load_or_migrate(&current, &legacy).scrollback_lines,
            900
        );
    }

    #[test]
    fn missing_both_configs_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = TerminalConfig::load_or_migrate(
            &dir.path().join("new.json"),
            &dir.path().join("old.json"),
        );
        assert_eq!(
            loaded.scrollback_lines,
            TerminalConfig::default().scrollback_lines
        );
        assert!(
            loaded.is_first_run(),
            "no settings anywhere is a first start"
        );
    }

    /// Only a start with no settings file anywhere offers the setup walkthrough: not one with
    /// a current file, nor one adopting a pre-rename file.
    #[test]
    fn a_first_start_is_one_with_no_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("old.json");
        let current = dir.path().join("new.json");

        TerminalConfig::default().save_to(&legacy);
        assert!(!TerminalConfig::load_or_migrate(&current, &legacy).is_first_run());
        assert!(current.exists(), "adopted");
        assert!(!TerminalConfig::load_or_migrate(&current, &legacy).is_first_run());
    }

    /// The system theme is stored by name and offered first.
    #[test]
    fn the_system_theme_round_trips_and_leads_the_list() {
        assert_eq!(
            serde_json::to_string(&ThemeChoice::System).expect("serialises"),
            "\"system\""
        );
        assert_eq!(ThemeChoice::ALL[0], ThemeChoice::System);
        assert_eq!(ThemeChoice::System.to_string(), "Use System Theme");
    }

    #[test]
    fn a_retired_startup_script_key_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(br#"{"startup_script":"/tmp/old.sh","scrollback_lines":200}"#)
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert_eq!(loaded.scrollback_lines, 200);
    }

    #[test]
    fn malformed_file_yields_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"{ not valid json ]")
            .unwrap();
        assert_eq!(
            TerminalConfig::load_from(&path).scrollback_lines,
            TerminalConfig::default().scrollback_lines
        );
    }

    fn kept_copies(dir: &Path, tag: &str) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(&format!(".{tag}-")))
            .collect()
    }

    #[test]
    fn duplicate_profile_names_are_made_unique_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            br#"{"profiles":[
                {"name":"Claude","command":"claude"},
                {"name":"Claude","command":"claude","args":["--model","opus"]},
                {"name":"Claude (2)","command":"agy"}]}"#,
        )
        .unwrap();
        let names: Vec<String> = TerminalConfig::load_from(&path)
            .profiles
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["Claude", "Claude (3)", "Claude (2)"]);
    }

    #[test]
    fn agy_profile_is_migrated_to_antigravity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            br#"{"default_profile":"Agy","profiles":[{"name":"Agy","command":"agy"}]}"#,
        )
        .unwrap();
        let cfg = TerminalConfig::load_from(&path);
        assert_eq!(cfg.profiles[0].name, "Antigravity");
        assert_eq!(cfg.default_profile.as_deref(), Some("Antigravity"));
    }

    #[test]
    fn load_problems_stay_with_the_parallel_test_that_created_them() {
        let ready = std::sync::Barrier::new(2);
        let checked = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                report_load_problem("synthetic invalid config".into());
                ready.wait();
                checked.wait();
                assert_eq!(
                    take_load_problem().as_deref(),
                    Some("synthetic invalid config")
                );
            });
            ready.wait();
            let problem = take_load_problem();
            checked.wait();
            assert!(
                problem.is_none(),
                "another test's error must not open a modal here"
            );
        });
    }

    #[test]
    fn an_invalid_file_is_kept_before_defaults_can_replace_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = br#"{ "scrollback_lines": 777, oops }"#;
        std::fs::File::create(&path)
            .unwrap()
            .write_all(original)
            .unwrap();

        let loaded = TerminalConfig::load_from(&path);
        assert!(
            take_load_problem().is_some(),
            "the fallback must be reported"
        );
        let copies = kept_copies(dir.path(), "invalid");
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(
            std::fs::read(dir.path().join(&copies[0])).unwrap(),
            original
        );

        loaded.save_to(&path);
        assert!(kept_copies(dir.path(), "external").is_empty());
    }

    #[test]
    fn a_threads_profile_is_kept_only_while_it_runs_the_threads_agent() {
        use agent_core::adapter::Driver;
        let mut config = TerminalConfig::default();
        let named = |id: &str, name: &str, driver: Driver| Profile {
            id: id.into(),
            name: name.into(),
            ..new_agent_profile(driver)
        };
        config.profiles = vec![
            named("claude-default", "Claude", Driver::Claude),
            named("claude-work", "Claude (work)", Driver::Claude),
            named("codex-default", "Codex", Driver::Codex),
        ];
        let id = |p: Option<&Profile>| p.map(|p| p.id.clone());
        assert_eq!(
            id(config.thread_profile(Some("claude-work"), Driver::Claude)),
            Some("claude-work".into()),
            "the profile the thread was opened with"
        );
        assert_eq!(
            id(config.thread_profile(Some("claude-work"), Driver::Codex)),
            Some("codex-default".into()),
            "switched to another agent: that agent's own"
        );
        assert_eq!(
            id(config.thread_profile(Some("deleted"), Driver::Claude)),
            Some("claude-default".into()),
            "a deleted profile falls back"
        );
        assert_eq!(
            id(config.thread_profile(None, Driver::Claude)),
            Some("claude-default".into())
        );
        assert_eq!(config.thread_profile(None, Driver::Agy), None);
    }

    #[test]
    fn a_hand_edit_is_picked_up_and_a_broken_one_suspends_saving() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = TerminalConfig::default();
        config.save_to(&path);
        assert!(matches!(config.check_disk_at(&path), DiskChange::Unchanged));

        std::fs::write(&path, br#"{"scrollback_lines": 4321}"#).unwrap();
        let DiskChange::Updated(edited) = config.check_disk_at(&path) else {
            panic!("a valid edit must be picked up");
        };
        assert_eq!(edited.scrollback_lines, 4321);
        assert!(matches!(edited.check_disk_at(&path), DiskChange::Unchanged));

        let broken = br#"{"scrollback_lines": 43"#;
        std::fs::write(&path, broken).unwrap();
        assert!(matches!(
            edited.check_disk_at(&path),
            DiskChange::Invalid(_)
        ));
        assert!(matches!(edited.check_disk_at(&path), DiskChange::Unchanged));
        edited.save_to(&path);
        assert_eq!(std::fs::read(&path).unwrap(), broken);
    }

    #[test]
    fn a_broken_legacy_file_is_not_replaced_by_migrated_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("antigravity-terminal.json");
        let current = dir.path().join("agent-terminal.json");
        std::fs::write(&legacy, b"{ broken").unwrap();

        let loaded = TerminalConfig::load_or_migrate(&current, &legacy);
        loaded.save_to(&current);
        assert!(
            !current.exists(),
            "writing the new file would make the old one unadoptable"
        );
        assert_eq!(std::fs::read(&legacy).unwrap(), b"{ broken");
    }

    #[test]
    fn editing_an_agents_command_to_another_name_keeps_its_profile() {
        use agent_core::adapter::Driver;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = TerminalConfig::default();
        let first = config.agent_profile_slot(Driver::Claude);
        let id = config.profiles[first].id.clone();
        let count = config.profiles.len();
        for command in ["claud", "/opt/bin/claude-nightly", "claude"] {
            let slot = config.agent_profile_slot(Driver::Claude);
            assert_eq!(config.profiles[slot].id, id, "{command}: another profile");
            config.profiles[slot].command = command.into();
        }
        assert_eq!(config.profiles.len(), count, "a duplicate Claude profile");

        let slot = config.agent_profile_slot(Driver::Claude);
        config.profiles[slot].command = "/opt/bin/claude-nightly".into();
        config.save_to(&path);
        let loaded = TerminalConfig::load_from(&path);
        let claude = loaded.agent_profile(Driver::Claude).expect("claude");
        assert_eq!(claude.id, id);
        assert_eq!(claude.command, "/opt/bin/claude-nightly");
        assert_eq!(profile_driver(claude), Some(Driver::Claude));
        assert_eq!(
            loaded
                .thread_profile(Some(&id), Driver::Claude)
                .map(|p| &p.id),
            Some(&id)
        );

        let wrapper = Profile {
            command: "/opt/bin/claude-wrapper".into(),
            ..Profile::default()
        };
        assert_eq!(profile_driver(&wrapper), None);
    }

    #[test]
    fn a_profiles_model_provider_round_trips_and_stores_no_key() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let old: Profile =
            serde_json::from_str(r#"{"id":"p-1","name":"Claude","command":"claude"}"#).unwrap();
        assert_eq!(old.provider, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("provider"));
        let local = Profile {
            provider: Some(ModelProvider {
                kind: ProviderKind::LiteLlm,
                base_url: Some("https://gw.example".into()),
                api_key_env: Some("GW_KEY".into()),
            }),
            ..new_agent_profile(agent_core::adapter::Driver::Codex)
        };
        let json = serde_json::to_string(&local).unwrap();
        assert!(
            json.contains(
                r#""provider":{"kind":"litellm","base_url":"https://gw.example","api_key_env":"GW_KEY"}"#
            ),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<Profile>(&json).unwrap(), local);
    }

    #[test]
    fn a_profiles_recorded_agent_round_trips_and_older_files_need_no_migration() {
        use agent_core::adapter::Driver;
        let old: Profile =
            serde_json::from_str(r#"{"id":"p-1","name":"Claude","command":"claude"}"#).unwrap();
        assert_eq!(old.driver, None);
        assert_eq!(profile_driver(&old), Some(Driver::Claude));
        assert!(!serde_json::to_string(&old).unwrap().contains("driver"));

        let recorded = Profile {
            command: "claude-nightly".into(),
            driver: Some(Driver::Claude),
            ..Profile::default()
        };
        let json = serde_json::to_string(&recorded).unwrap();
        assert!(json.contains(r#""driver":"claude""#), "{json}");
        let back: Profile = serde_json::from_str(&json).unwrap();
        assert_eq!(back, recorded);
        assert_eq!(profile_driver(&back), Some(Driver::Claude));

        let moved = Profile {
            command: "/usr/bin/codex".into(),
            ..recorded
        };
        assert_eq!(profile_driver(&moved), Some(Driver::Codex));
        assert_eq!(
            new_agent_profile(Driver::Agy).driver,
            Some(Driver::Agy),
            "a profile made for an agent records it"
        );
    }

    #[test]
    fn a_half_typed_setting_is_validated_but_saved_only_on_commit() {
        let saved = vec!["--verbose".to_string()];
        let parse = |text: &str| -> Result<Vec<String>, String> {
            if text.matches('\'').count() % 2 == 1 {
                Err("Unfinished quote".into())
            } else {
                Ok(text.split_whitespace().map(str::to_owned).collect())
            }
        };
        for typed in ["-", "--m", "--model", "--model o", "--model opus"] {
            assert_eq!(
                field_change(parse(typed), &saved, false),
                FieldChange::Keep,
                "{typed:?} was saved while typing"
            );
        }
        assert_eq!(
            field_change(parse("--model opus"), &saved, true),
            FieldChange::Persist(vec!["--model".to_string(), "opus".to_string()])
        );
        for commit in [false, true] {
            assert_eq!(
                field_change(parse("--model 'op"), &saved, commit),
                FieldChange::Invalid("Unfinished quote".into())
            );
        }
        assert_eq!(
            field_change(parse("--verbose"), &saved, true),
            FieldChange::Keep
        );
    }

    #[test]
    fn an_older_builds_0644_backup_is_made_private_when_reused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let broken = br#"{ "env": {"TOKEN": "s3cret"}, oops }"#;
        std::fs::write(&path, broken).unwrap();
        let old = dir.path().join("config.json.invalid-1");
        std::fs::write(&old, broken).unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        let kept = keep_copy(&path, "invalid").expect("kept");
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "kept copy is {:o}", mode & 0o777);
        let mode = std::fs::metadata(&old).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the old copy is {:o}", mode & 0o777);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, broken).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, broken).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("config.json.invalid-1");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let kept = keep_copy(&path, "invalid").expect("kept");
        assert_ne!(kept, link, "a symlink was reused");
        let meta = std::fs::symlink_metadata(&kept).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let mode = std::fs::metadata(&elsewhere).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "the link's target was touched");
    }

    #[test]
    fn a_hard_linked_backup_is_not_chmodded_and_a_fresh_copy_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let broken = br#"{ "env": {"TOKEN": "s3cret"}, oops }"#;
        std::fs::write(&path, broken).unwrap();
        let other = dir.path().join("someone-elses-file");
        std::fs::write(&other, broken).unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o644)).unwrap();
        let linked = dir.path().join("config.json.invalid-1");
        std::fs::hard_link(&other, &linked).unwrap();

        let kept = keep_copy(&path, "invalid").expect("kept");
        let mode = std::fs::metadata(&other).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "the shared inode was chmodded");
        assert_ne!(kept, linked, "a hard-linked backup was reused");
        let meta = std::fs::symlink_metadata(&kept).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&kept).unwrap(), broken);
    }

    #[test]
    fn a_kept_copy_of_a_private_config_is_private_too() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, br#"{ "env": {"TOKEN": "s3cret"}, oops }"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        TerminalConfig::load_from(&path);
        let _ = take_load_problem();
        let copies = kept_copies(dir.path(), "invalid");
        assert_eq!(copies.len(), 1, "{copies:?}");
        let mode = std::fs::metadata(dir.path().join(&copies[0]))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "kept copy is {:o}", mode & 0o777);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = TerminalConfig::default();
        config.save_to(&path);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, br#"{"scrollback_lines": 1234}"#).unwrap();
        config.save_to(&path);
        let copies = kept_copies(dir.path(), "external");
        assert_eq!(copies.len(), 1, "{copies:?}");
        let mode = std::fs::metadata(dir.path().join(&copies[0]))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "kept copy is {:o}", mode & 0o777);
    }

    #[test]
    fn a_file_broken_across_launches_is_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{ broken").unwrap();
        TerminalConfig::load_from(&path);
        TerminalConfig::load_from(&path);
        assert_eq!(kept_copies(dir.path(), "invalid").len(), 1);
    }

    #[test]
    fn a_save_keeps_an_edit_made_behind_its_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = TerminalConfig::default();
        config.save_to(&path);

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, br#"{"scrollback_lines": 1234}"#).unwrap();

        config.save_to(&path);
        let copies = kept_copies(dir.path(), "external");
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert!(std::fs::read_to_string(dir.path().join(&copies[0]))
            .unwrap()
            .contains("1234"));

        config.save_to(&path);
        assert_eq!(kept_copies(dir.path(), "external").len(), 1);
    }

    #[test]
    fn a_2x_config_loads_into_3_0_with_the_agent_fields_defaulted() {
        use agent_core::adapter::{Driver, Mode};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            br#"{
              "scrollback_lines": 5000,
              "default_profile": "Agy",
              "restore_session": true,
              "profiles": [
                {"name": "Claude", "command": "claude", "args": ["--verbose"]},
                {"name": "Agy", "command": "/opt/agy/bin/agy", "env_file": "~/.agy.env"},
                {"name": "Gemini", "command": "gemini"}
              ]
            }"#,
        )
        .unwrap();
        let config = TerminalConfig::load_from(&path);
        assert_eq!(config.scrollback_lines, 5000);
        assert_eq!(config.default_agent, None);
        assert!(!config.sidebar_collapsed);
        assert!(
            !config.skip_load_animation,
            "an older file plays the splash"
        );
        assert!(
            !config.reopen_last_thread,
            "an older file starts with no thread open"
        );
        assert!(
            config.list_outside_sessions,
            "an older file keeps listing the agents' own sessions"
        );
        let claude = config.agent_profile(Driver::Claude).expect("claude");
        assert_eq!(claude.args, ["--verbose"]);
        assert!(!claude.disabled);
        assert_eq!(claude.default_model, None);
        assert_eq!(claude.default_mode, None);
        assert_eq!(
            claude.provider, None,
            "an older file stays on the vendor's models"
        );
        let agy = config
            .agent_profile(Driver::Agy)
            .expect("agy by its binary name");
        assert_eq!(agy.env_file.as_deref(), Some("~/.agy.env"));
        assert_eq!(config.agent_profile_index(Driver::Agy), Some(1));
        assert_eq!(
            profile_driver(&config.profiles[2]),
            None,
            "gemini has no adapter"
        );

        let mut config = config;
        config.default_agent = Some(Driver::Agy);
        config.sidebar_collapsed = true;
        config.skip_load_animation = true;
        config.reopen_last_thread = true;
        config.list_outside_sessions = false;
        config.profiles[0].default_model = Some("opus".into());
        config.profiles[0].default_mode = Some(Mode::AcceptEdits);
        config.profiles[0].default_effort = Some("high".into());
        config.profiles[1].disabled = true;
        config.profiles[0].available_for_delegation = true;
        config.save_to(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        let gemini_json = text.split("\"Gemini\"").nth(1).unwrap_or_default();
        assert!(!gemini_json.contains("default_model") && !gemini_json.contains("disabled"));
        let back = TerminalConfig::load_from(&path);
        assert_eq!(back.default_agent, Some(Driver::Agy));
        assert!(back.sidebar_collapsed);
        assert!(back.skip_load_animation);
        assert!(back.reopen_last_thread);
        assert!(!back.list_outside_sessions, "turned off, it stays off");
        assert_eq!(back.profiles[0].default_model.as_deref(), Some("opus"));
        assert_eq!(back.profiles[0].default_mode, Some(Mode::AcceptEdits));
        assert_eq!(back.profiles[0].default_effort.as_deref(), Some("high"));
        assert!(back.profiles[1].disabled);
        assert!(back.profiles[0].available_for_delegation);
        assert!(!back.profiles[1].available_for_delegation);
    }

    #[test]
    fn quick_replies_default_on_and_round_trip_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(TerminalConfig::default().suggest_quick_replies);
        std::fs::write(&path, br#"{"scrollback_lines": 5000}"#).unwrap();
        let mut config = TerminalConfig::load_from(&path);
        assert!(config.suggest_quick_replies, "an older file suggests them");
        config.suggest_quick_replies = false;
        config.save_to(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"suggest_quick_replies\": false"), "{text}");
        assert!(!TerminalConfig::load_from(&path).suggest_quick_replies);
    }

    #[test]
    fn worker_sandboxed_commands_default_on_and_round_trip_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(TerminalConfig::default().worker_sandboxed_commands);
        std::fs::write(&path, br#"{"scrollback_lines": 5000}"#).unwrap();
        let mut config = TerminalConfig::load_from(&path);
        assert!(config.worker_sandboxed_commands, "an older file has it on");
        config.worker_sandboxed_commands = false;
        config.save_to(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"worker_sandboxed_commands\": false"),
            "{text}"
        );
        assert!(!TerminalConfig::load_from(&path).worker_sandboxed_commands);
        config.worker_sandboxed_commands = true;
        config.save_to(&path);
        assert!(TerminalConfig::load_from(&path).worker_sandboxed_commands);
    }

    #[test]
    fn the_default_agent_follows_the_choice_then_the_profile_then_what_is_installed() {
        use agent_core::adapter::Driver::{self, Agy, Claude};
        let all = |_| true;
        assert_eq!(
            choose_default_agent(Some(Agy), Some(Claude), all),
            Some(Agy)
        );
        assert_eq!(choose_default_agent(None, Some(Agy), all), Some(Agy));
        assert_eq!(choose_default_agent(None, None, all), Some(Claude));
        let only_agy = |d| d == Agy;
        assert_eq!(
            choose_default_agent(Some(Claude), None, only_agy),
            Some(Agy)
        );
        assert_eq!(choose_default_agent(None, None, |_| false), None);
        assert_eq!(
            choose_default_agent(None, None, |d| d == Driver::Codex),
            Some(Driver::Codex)
        );
    }

    #[test]
    fn a_codex_profile_is_recognised_by_its_binary_and_created_on_demand() {
        use agent_core::adapter::Driver;
        let profile = new_agent_profile(Driver::Codex);
        assert_eq!(
            (profile.name.as_str(), profile.command.as_str()),
            ("Codex", "codex")
        );
        assert_eq!(profile_driver(&profile), Some(Driver::Codex));
        let wrapped = Profile {
            command: "/opt/bin/Codex".into(),
            ..Profile::default()
        };
        assert_eq!(profile_driver(&wrapped), Some(Driver::Codex));
    }

    #[test]
    fn default_model_is_pulled_from_agent_settings() {
        use agent_core::adapter::Driver;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let claude_dir = home.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            br#"{"model": "claude-sonnet-4-6"}"#,
        )
        .unwrap();
        assert_eq!(
            agent_settings_model(Driver::Claude, Some(home)),
            Some("claude-sonnet-4-6".to_string())
        );

        let agy_dir = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&agy_dir).unwrap();
        std::fs::write(
            agy_dir.join("settings.json"),
            br#"{"model": "Gemini 3.8 Flash (High)"}"#,
        )
        .unwrap();
        assert_eq!(
            agent_settings_model(Driver::Agy, Some(home)),
            Some("gemini-3.8-flash-high".to_string())
        );

        let codex_dir = home.join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("config.toml"),
            b"model = \"gpt-5-codex\"\n\n[other]\nfoo = \"bar\"\n",
        )
        .unwrap();
        assert_eq!(
            agent_settings_model(Driver::Codex, Some(home)),
            Some("gpt-5-codex".to_string())
        );

        let dir2 = tempfile::tempdir().unwrap();
        let home2 = dir2.path();
        let codex_dir2 = home2.join(".codex");
        std::fs::create_dir_all(&codex_dir2).unwrap();
        std::fs::write(
            codex_dir2.join("models_cache.json"),
            br#"{"models": [{"slug": "gpt-6.1-sol"}]}"#,
        )
        .unwrap();
        assert_eq!(
            agent_settings_model(Driver::Codex, Some(home2)),
            Some("gpt-6.1-sol".to_string())
        );

        let mut claude_profile = Profile {
            command: "claude".into(),
            ..Profile::default()
        };
        assert_eq!(
            claude_profile.effective_default_model(Some(home)),
            Some("claude-sonnet-4-6".to_string())
        );
        claude_profile.default_model = Some("opus".into());
        assert_eq!(
            claude_profile.effective_default_model(Some(home)),
            Some("opus".to_string())
        );
    }

    fn write_config(dir: &Path, json: &str) -> PathBuf {
        let path = dir.join("config.json");
        std::fs::write(&path, json).unwrap();
        path
    }

    fn ids(config: &TerminalConfig) -> Vec<String> {
        config.profiles.iter().map(|p| p.id.clone()).collect()
    }

    #[test]
    fn profile_id_format_matches_the_contract() {
        for _ in 0..200 {
            let id = new_profile_id();
            assert!(is_valid_profile_id(&id), "{id}");
            assert_eq!(id.len(), 18);
            assert!(id.starts_with("p-"));
        }
        assert!(!is_valid_profile_id(""));
        assert!(!is_valid_profile_id("Upper"));
        assert!(!is_valid_profile_id("has space"));
        assert!(!is_valid_profile_id("under_score"));
        assert!(!is_valid_profile_id(&"a".repeat(65)));
        assert!(is_valid_profile_id(&"a".repeat(64)));
        let unique: std::collections::HashSet<_> = (0..1000).map(|_| new_profile_id()).collect();
        assert_eq!(unique.len(), 1000);
    }

    #[test]
    fn migration_assigns_each_missing_id_once_and_persists_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            r#"{"profiles":[{"name":"Claude","command":"claude"},{"name":"Tool","command":"tool"}]}"#,
        );
        let first = TerminalConfig::load_from(&path);
        assert!(first.profiles.iter().all(|p| is_valid_profile_id(&p.id)));
        assert_ne!(first.profiles[0].id, first.profiles[1].id);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains(&first.profiles[0].id));
        let second = TerminalConfig::load_from(&path);
        assert_eq!(ids(&first), ids(&second));
        assert!(!second.ids_assigned.get());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), on_disk);
    }

    #[test]
    fn ids_survive_save_load_rename_and_reorder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = TerminalConfig::default();
        let before = ids(&config);
        config.profiles[0].name = "Renamed".to_string();
        config.profiles.reverse();
        config.save_to(&path);
        let loaded = TerminalConfig::load_from(&path);
        let mut expected = before.clone();
        expected.reverse();
        assert_eq!(ids(&loaded), expected);
        assert_eq!(loaded.profile_by_id(&before[0]).unwrap().name, "Renamed");
        assert!(loaded.profile_by_id("p-missing").is_none());
    }

    #[test]
    fn duplicate_ids_are_repaired_first_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            r#"{"profiles":[
                {"id":"same","name":"A","command":"a"},
                {"id":"same","name":"B","command":"b"},
                {"id":"same","name":"C","command":"c"},
                {"id":"BAD ID","name":"D","command":"d"}]}"#,
        );
        let config = TerminalConfig::load_from(&path);
        assert_eq!(config.profiles[0].id, "same");
        let all = ids(&config);
        let unique: std::collections::HashSet<_> = all.iter().collect();
        assert_eq!(unique.len(), 4);
        assert!(all.iter().all(|id| is_valid_profile_id(id)));
        let again = TerminalConfig::load_from(&path);
        assert_eq!(ids(&again), all);
    }

    #[test]
    fn a_duplicated_profile_gets_a_new_id() {
        let original = new_agent_profile(agent_core::adapter::Driver::Claude);
        let copy = original.duplicate("Claude copy");
        assert_ne!(copy.id, original.id);
        assert!(is_valid_profile_id(&copy.id));
        assert_eq!(copy.name, "Claude copy");
        assert_eq!(copy.command, original.command);
        assert_ne!(
            new_agent_profile(agent_core::adapter::Driver::Codex).id,
            new_agent_profile(agent_core::adapter::Driver::Codex).id
        );
    }

    #[test]
    fn a_default_profile_has_an_id_but_an_absent_one_reads_as_empty() {
        let profile = Profile::default();
        assert!(is_valid_profile_id(&profile.id));
        assert_ne!(Profile::default().id, profile.id);
        let parsed: Profile = serde_json::from_str(r#"{"name":"x","command":"x"}"#).unwrap();
        assert!(parsed.id.is_empty());
    }

    #[test]
    fn a_hand_edit_without_an_id_is_repaired_and_saved_once_without_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = TerminalConfig::default();
        config.save_to(&path);
        let known = ids(&config);

        let mut edited: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        edited["profiles"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"name": "Hand", "command": "hand"}));
        std::fs::write(&path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();

        let DiskChange::Updated(updated) = config.check_disk_at(&path) else {
            panic!("a valid hand edit should be picked up");
        };
        assert_eq!(updated.profiles.len(), known.len() + 1);
        assert_eq!(ids(&updated)[..known.len()], known[..]);
        let new_id = updated.profiles.last().unwrap().id.clone();
        assert!(is_valid_profile_id(&new_id));
        assert!(std::fs::read_to_string(&path).unwrap().contains(&new_id));
        assert!(matches!(
            updated.check_disk_at(&path),
            DiskChange::Unchanged
        ));
        assert!(!updated.ids_assigned.get());
        let backups = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".external-"))
            .count();
        assert_eq!(backups, 0);
    }

    #[test]
    fn profile_ids_round_trip_through_json() {
        let config = TerminalConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        let back: TerminalConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(ids(&back), ids(&config));
        assert!(ids(&back).iter().all(|id| is_valid_profile_id(id)));
    }
}
