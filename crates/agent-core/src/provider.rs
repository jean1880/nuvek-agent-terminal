//! Running Claude or Codex on a local or self-hosted model server (Ollama, LM Studio, LiteLLM)
//! instead of its vendor's own.
//!
//! Nothing here talks to a server: a [`ModelProvider`] is what a profile stores, [`ModelProvider::launch`]
//! is what the agent process is started with, and [`parse_models`] reads the server's model list
//! (`GET <base>/v1/models`, OpenAI's shape, which all three serve).
//!
//! - Claude: `ANTHROPIC_BASE_URL` at the server's root (its Anthropic-compatible
//!   `/v1/messages`), and the key from an `apiKeyHelper` ([`KEY_FILE_HELPER`]). Ollama and LM
//!   Studio ignore the key's value but Claude Code requires one, so each has its documented
//!   placeholder.
//! - Codex: a custom provider given with `-c`, since `app-server` takes no `--oss`. The ids
//!   `openai`, `ollama` and `lmstudio` are reserved by Codex, so the app's has its own.
//!
//! An API key is never stored: the profile names the environment variable holding it.

use serde::{Deserialize, Serialize};

use crate::adapter::Driver;

/// The Codex provider id the app defines (`model_providers.<id>`): not one Codex reserves.
pub const CODEX_PROVIDER_ID: &str = "agent_terminal";

/// The most models a server's list may contribute; the rest are dropped.
pub const MAX_MODELS: usize = 500;

/// The longest model id kept.
const MAX_MODEL_ID: usize = 200;

/// The kinds of server a profile can point at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Ollama,
    #[serde(rename = "lm_studio")]
    LmStudio,
    #[serde(rename = "litellm")]
    LiteLlm,
    Vllm,
    #[serde(rename = "llama_cpp")]
    LlamaCpp,
    #[serde(rename = "sglang")]
    SgLang,
    #[serde(rename = "localai")]
    LocalAi,
    Jan,
    #[serde(rename = "text_generation_webui")]
    TextGenWebUi,
    /// Any other server with an OpenAI-compatible API: it has no default address.
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
}

impl ProviderKind {
    /// The kinds Claude and Codex can run on, in the order Settings lists them: each verified
    /// with them (Anthropic-compatible `/v1/messages` for Claude, `/v1/responses` for Codex).
    pub const ALL: [ProviderKind; 3] = [
        ProviderKind::Ollama,
        ProviderKind::LmStudio,
        ProviderKind::LiteLlm,
    ];

    /// The kinds the Local agent can run on, in the order Settings lists them: every server
    /// that serves OpenAI-compatible `/v1/models` and streamed `/v1/chat/completions` with tool
    /// calls (the Local agent's whole need), then any other such server. Guarded by
    /// `local_lists_every_kind`.
    pub const LOCAL: [ProviderKind; 10] = [
        ProviderKind::Ollama,
        ProviderKind::LmStudio,
        ProviderKind::Vllm,
        ProviderKind::LlamaCpp,
        ProviderKind::SgLang,
        ProviderKind::LocalAi,
        ProviderKind::Jan,
        ProviderKind::TextGenWebUi,
        ProviderKind::LiteLlm,
        ProviderKind::OpenAiCompatible,
    ];

    /// Whether a model on this kind of server costs nothing per token unless the user says
    /// otherwise. A gateway (LiteLLM) and a server of unknown kind may proxy a paid cloud
    /// model, so they are metered until the profile says it is free.
    pub fn free_by_default(self) -> bool {
        match self {
            ProviderKind::Ollama
            | ProviderKind::LmStudio
            | ProviderKind::Vllm
            | ProviderKind::LlamaCpp
            | ProviderKind::SgLang
            | ProviderKind::LocalAi
            | ProviderKind::Jan
            | ProviderKind::TextGenWebUi => true,
            ProviderKind::LiteLlm | ProviderKind::OpenAiCompatible => false,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::Ollama => "Ollama",
            ProviderKind::LmStudio => "LM Studio",
            ProviderKind::LiteLlm => "LiteLLM",
            ProviderKind::Vllm => "vLLM",
            ProviderKind::LlamaCpp => "llama.cpp server",
            ProviderKind::SgLang => "SGLang",
            ProviderKind::LocalAi => "LocalAI",
            ProviderKind::Jan => "Jan",
            ProviderKind::TextGenWebUi => "text-generation-webui",
            ProviderKind::OpenAiCompatible => "Other (OpenAI-compatible)",
        }
    }

    /// Where the server listens when it runs on this machine with its own defaults (from each
    /// server's documentation, 2026-10). Empty for [`ProviderKind::OpenAiCompatible`]: its
    /// address must be given.
    pub fn default_base_url(self) -> &'static str {
        match self {
            ProviderKind::Ollama => "http://localhost:11434",
            ProviderKind::LmStudio => "http://localhost:1234",
            ProviderKind::LiteLlm => "http://localhost:4000",
            ProviderKind::Vllm => "http://localhost:8000",
            // The port its documentation's examples use; a build may be started on another.
            ProviderKind::LlamaCpp => "http://localhost:8080",
            ProviderKind::SgLang => "http://localhost:30000",
            ProviderKind::LocalAi => "http://localhost:8080",
            ProviderKind::Jan => "http://127.0.0.1:1337",
            ProviderKind::TextGenWebUi => "http://localhost:5000",
            ProviderKind::OpenAiCompatible => "",
        }
    }

    /// What a server of this kind needs set up to call tools, for Settings to say when a model
    /// answers without them. `None`: nothing beyond a model that supports them.
    pub fn tool_setup_hint(self) -> Option<&'static str> {
        match self {
            ProviderKind::Vllm => {
                Some("vLLM calls tools only when started with --enable-auto-tool-choice --tool-call-parser <parser>")
            }
            ProviderKind::SgLang => Some("SGLang calls tools only when started with --tool-call-parser <parser>"),
            ProviderKind::LlamaCpp => Some("llama.cpp calls tools only with its Jinja chat templates (--jinja)"),
            ProviderKind::TextGenWebUi => {
                Some("text-generation-webui runs only the model it has loaded, whichever is picked here")
            }
            _ => None,
        }
    }

    /// The token Claude Code is given when no key is configured: the value each server's own
    /// documentation uses. The server ignores it unless it was set up to require a key.
    fn placeholder_token(self) -> &'static str {
        match self {
            ProviderKind::Ollama => "ollama",
            ProviderKind::LmStudio => "lmstudio",
            ProviderKind::LiteLlm => "litellm",
            // Never offered for Claude; a value any of them ignores without a key set.
            _ => "local",
        }
    }
}

/// A profile's model server: what kind it is, where (`None`: the kind's default on this
/// machine), and the name of the environment variable holding its API key, if it needs one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProvider {
    pub kind: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

/// What an agent process gets for its provider: arguments to add after the profile's own,
/// environment to set (after the profile's, so it wins), and variables to remove first.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ProviderLaunch {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
}

/// Names the variables but never shows their values: one is the API key.
impl std::fmt::Debug for ProviderLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderLaunch")
            .field("args", &self.args)
            .field(
                "env",
                &self.env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            )
            .field("unset", &self.unset)
            .finish()
    }
}

/// Claude Code variables that would send its requests somewhere other than the provider, or
/// authenticate it as someone else (its keys and tokens, the file descriptors and helpers that
/// hand it one, an Anthropic profile and the federation variables, the third-party providers):
/// removed from a provider launch, and blanked in its settings overlay. `ANTHROPIC_CUSTOM_HEADERS`
/// goes with every request, so it may carry another account's credentials to the server. From
/// Claude Code 2.1.309.
const CLAUDE_UNSET: [&str; 28] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_ORGANIZATION_ID",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_GATEWAY_TOKEN",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "CLAUDE_CODE_CUSTOM_OAUTH_URL",
    "CLAUDE_CODE_FEDERATION_CACHE_DIR",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
];

/// Carries a provider launch's key from the launch to its spawn, and is never exported: the spawn
/// takes it out of the environment, writes it to a private key file for that one process
/// (`agent_kit::provider_key`) and binds the overlay's `apiKeyHelper` to read that file
/// ([`bind_key_file_args`]). Every child Claude starts inherits its environment, so a key there
/// would be one `env` away from the model. An inherited one is removed first. A helper in the
/// overlay wins over a settings file's `apiKeyHelper` and `env` tokens, and over the process's
/// (seen live with Claude Code 2.1.309), with the tokens blanked beside it.
pub const CLAUDE_KEY_VAR: &str = "AGENT_TERMINAL_PROVIDER_KEY";

/// Stands for the overlay's `apiKeyHelper` until the spawn binds it to the key file it wrote
/// ([`bind_key_file_args`]); a command line still holding it is never started.
pub const KEY_FILE_HELPER: &str = "\u{1}agent-terminal:key-file";

/// The overlay's `apiKeyHelper` without a key configured: the server's placeholder, no secret.
fn placeholder_helper(token: &str) -> String {
    format!("printf %s '{token}'")
}

/// The overlay's `apiKeyHelper` for the key file at `path`: `cat` of it, the path quoted.
pub fn key_file_helper(path: &str) -> String {
    format!("cat -- '{}'", path.replace('\'', r"'\''"))
}

/// Binds the [`KEY_FILE_HELPER`] of a `--settings` overlay in `args` to read the key file at
/// `path`. Whether one was there: a launch with a key needs its file written first.
pub fn bind_key_file_args(args: &mut [String], path: &str) -> bool {
    let mut bound = false;
    for arg in args.iter_mut() {
        if !arg.contains("agent-terminal:key-file") {
            continue;
        }
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(arg) else {
            continue;
        };
        let Some(helper) = value.get_mut("apiKeyHelper") else {
            continue;
        };
        if helper.as_str() != Some(KEY_FILE_HELPER) {
            continue;
        }
        *helper = key_file_helper(path).into();
        *arg = value.to_string();
        bound = true;
    }
    bound
}

/// Whether `args` still holds an unbound [`KEY_FILE_HELPER`]: never started that way.
pub fn needs_key_file(args: &[String]) -> bool {
    let marker = serde_json::Value::from(KEY_FILE_HELPER).to_string();
    let marker = marker.trim_matches('"');
    args.iter().any(|a| a.contains(marker))
}

/// Stands for the thread's model in a provider launch's environment until the spawn binds it
/// ([`bind_thread_model`]); never exported itself (the control character keeps it from passing
/// for a model id).
pub const THREAD_MODEL: &str = "\u{1}agent-terminal:thread-model";

/// What Claude Code picks a model through on its own: the session's model when no `--model` is
/// given, the `opus`, `sonnet`, `haiku` and `fable` aliases (its background tasks among them,
/// and the older small-fast-model name for them), its subagents and the auto-mode classifier.
/// On a model server these would name Anthropic models the server does not have, so all of them
/// name the thread's model; an inherited value is removed first, so none leaks through.
pub const CLAUDE_MODEL_VARS: [&str; 9] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_AUTO_MODE_MODEL",
];

/// Binds a launch environment's [`THREAD_MODEL`] values to `model`, the model the process starts
/// on; with none known, those variables are dropped rather than exported unbound.
pub fn bind_thread_model(env: &mut Vec<(String, String)>, model: Option<&str>) {
    match model.filter(|m| !m.trim().is_empty()) {
        Some(model) => {
            for (_, value) in env.iter_mut().filter(|(_, v)| v == THREAD_MODEL) {
                *value = model.to_owned();
            }
        }
        None => env.retain(|(_, v)| v != THREAD_MODEL),
    }
}

/// Where a `--settings` flag is in `args`: the index of the flag and its value (`--settings
/// <value>` or `--settings=<value>`). A flag with no value is `Err`.
pub(crate) fn settings_flags(args: &[String]) -> Result<Vec<(usize, usize, String)>, String> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if let Some(value) = args[i].strip_prefix("--settings=") {
            found.push((i, i, value.to_owned()));
        } else if args[i] == "--settings" {
            let value = args
                .get(i + 1)
                .ok_or_else(|| "The profile's --settings has no value".to_owned())?;
            found.push((i, i + 1, value.clone()));
            i += 1;
        }
        i += 1;
    }
    Ok(found)
}

/// Every `--settings` in a command line made one, since Claude Code reads only the last: the
/// objects merged in order, a later one's top-level key replacing an earlier one's whole (so an
/// app-made block, a delegated worker's `sandbox`, is never mixed with a `sandbox` of the
/// profile's), kept where the last flag was. One or none: unchanged. With more than one, a
/// value that is not an inline JSON object (a file) is `Err`, since it cannot be merged without
/// reading it.
pub fn collapse_settings(args: Vec<String>) -> Result<Vec<String>, String> {
    let found = settings_flags(&args)?;
    if found.len() < 2 {
        return Ok(args);
    }
    let mut merged = serde_json::Map::new();
    for (_, _, value) in &found {
        let object = serde_json::from_str::<serde_json::Value>(value)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .ok_or_else(|| {
                "A --settings that is not inline JSON cannot be merged with the app's own \
                 settings: give it as inline JSON instead"
                    .to_owned()
            })?;
        merged.extend(object);
    }
    let Some(&(last_flag, _, _)) = found.last() else {
        return Ok(args);
    };
    let skip: Vec<usize> = found.iter().flat_map(|(a, b, _)| *a..=*b).collect();
    let mut out = Vec::with_capacity(args.len());
    for (i, arg) in args.into_iter().enumerate() {
        if i == last_flag {
            out.push("--settings".to_owned());
            out.push(serde_json::Value::Object(merged.clone()).to_string());
        } else if !skip.contains(&i) {
            out.push(arg);
        }
    }
    Ok(out)
}

/// A profile's own arguments (`profile_args`) followed by what its provider launch adds
/// (`launch_args`). Claude Code reads only the last `--settings`, so when the launch carries its
/// overlay ([`ModelProvider::args`]) a `--settings` of the profile's own is not passed beside it
/// but merged under it: the profile's object, with the overlay's keys on top (its `env` merged
/// variable by variable, the overlay's winning). Only inline JSON can be merged here, without
/// reading a file: a file path, or a value that is not a JSON object, refuses the launch with
/// the reason, rather than be dropped. With no overlay the arguments go through as they are.
pub fn with_profile_settings(
    profile_args: &[String],
    launch_args: Vec<String>,
) -> Result<Vec<String>, String> {
    let overlay_at = settings_flags(&launch_args)?;
    let own = settings_flags(profile_args)?;
    let mut out: Vec<String> = Vec::with_capacity(profile_args.len() + launch_args.len());
    let (Some((_, overlay_value_at, overlay)), Some((_, _, user))) =
        (overlay_at.last(), own.last())
    else {
        out.extend(profile_args.iter().cloned());
        out.extend(launch_args);
        return Ok(out);
    };
    if !user.trim_start().starts_with('{') {
        return Err(format!(
            "The profile passes --settings {user}, a file, which cannot be merged with the model \
             server's settings: give it as inline JSON instead, or move its keys to Claude's \
             settings.json."
        ));
    }
    let not_object = || "The profile's --settings is not a JSON object".to_owned();
    let mut merged: serde_json::Map<String, serde_json::Value> = serde_json::from_str(user)
        .ok()
        .and_then(|v: serde_json::Value| v.as_object().cloned())
        .ok_or_else(not_object)?;
    let overlay: serde_json::Map<String, serde_json::Value> = serde_json::from_str(overlay)
        .ok()
        .and_then(|v: serde_json::Value| v.as_object().cloned())
        .ok_or_else(|| "The model server's settings are not a JSON object".to_owned())?;
    for (key, value) in overlay {
        match (merged.get_mut(&key), value) {
            (Some(serde_json::Value::Object(mine)), serde_json::Value::Object(theirs)) => {
                mine.extend(theirs);
            }
            (Some(_), serde_json::Value::Object(_)) => {
                return Err(format!(
                    "The profile's --settings has a \"{key}\" that is not an object"
                ));
            }
            (_, value) => {
                merged.insert(key, value);
            }
        }
    }
    let skip: Vec<usize> = own.iter().flat_map(|(a, b, _)| *a..=*b).collect();
    out.extend(
        profile_args
            .iter()
            .enumerate()
            .filter(|(i, _)| !skip.contains(i))
            .map(|(_, a)| a.clone()),
    );
    let overlay_value_at = *overlay_value_at;
    out.extend(launch_args.into_iter().enumerate().map(|(i, a)| {
        if i == overlay_value_at {
            serde_json::Value::Object(merged.clone()).to_string()
        } else {
            a
        }
    }));
    Ok(out)
}

/// [`bind_thread_model`] for the `--settings` overlay a provider launch gave Claude
/// ([`ModelProvider::args`]): its [`THREAD_MODEL`] values name `model`, or go with none known. Any
/// other `--settings` (a profile's own) is left as it is.
pub fn bind_thread_model_args(args: &mut [String], model: Option<&str>) {
    let model = model.filter(|m| !m.trim().is_empty());
    let mut settings_next = false;
    for arg in args.iter_mut() {
        if !std::mem::replace(&mut settings_next, arg == "--settings") {
            continue;
        }
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(arg) else {
            continue;
        };
        let Some(env) = value
            .get_mut("env")
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        let marked: Vec<String> = env
            .iter()
            .filter(|(_, v)| v.as_str() == Some(THREAD_MODEL))
            .map(|(k, _)| k.clone())
            .collect();
        if marked.is_empty() {
            continue;
        }
        for name in marked {
            match model {
                Some(model) => {
                    env.insert(name, model.into());
                }
                None => {
                    env.remove(&name);
                }
            }
        }
        *arg = value.to_string();
    }
}

/// Whether a launch's arguments and environment run its agent on a model server: what
/// [`ModelProvider::launch`] gave it (Claude's thread-model placeholder, Codex's provider).
pub fn launch_on_server(args: &[String], env: &[(String, String)]) -> bool {
    let codex = format!("model_provider={}", toml_string(CODEX_PROVIDER_ID));
    env.iter().any(|(_, v)| v == THREAD_MODEL) || args.contains(&codex)
}

/// Whether `driver` can run on a provider. agy only speaks to Google's own models; the Local agent
/// runs on nothing else.
pub fn supports(driver: Driver) -> bool {
    match driver {
        Driver::Claude | Driver::Codex | Driver::Local => true,
        Driver::Agy => false,
    }
}

/// Whether `driver` must have a provider: the Local agent has no vendor to fall back to, so a
/// profile without one runs on the default server kind's address on this machine.
pub fn required(driver: Driver) -> bool {
    matches!(driver, Driver::Local)
}

/// `text` as a server base URL: `http://` or `https://`, a host, no credentials, query or
/// fragment, and nothing that needs quoting. A trailing `/` or `/v1` is dropped, since each
/// agent adds its own path. The error says what is wrong, for Settings to show.
pub fn normalize_base_url(text: &str) -> Result<String, String> {
    let text = text.trim();
    let rest = text
        .strip_prefix("http://")
        .or_else(|| text.strip_prefix("https://"))
        .ok_or_else(|| "Use an http:// or https:// address".to_owned())?;
    if text
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\\' | '<' | '>' | '`'))
    {
        return Err("The address has a character it cannot contain".to_owned());
    }
    if text.contains('?') || text.contains('#') {
        return Err("Leave out any query (?) or fragment (#)".to_owned());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err("Leave credentials out of the address; name a key variable instead".to_owned());
    }
    // `[v6]` or `[v6]:port`, else `host` or `host:port`.
    let (host, port) = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (inside, after) = bracketed
                .split_once(']')
                .ok_or_else(|| "The address has an unclosed [".to_owned())?;
            match after {
                "" => (inside, None),
                _ => (
                    inside,
                    Some(
                        after
                            .strip_prefix(':')
                            .ok_or_else(|| "The address has text after its host".to_owned())?,
                    ),
                ),
            }
        }
        None => match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    if port.is_some_and(|p| p.parse::<u16>().is_err()) {
        return Err("The port is not a number from 0 to 65535".to_owned());
    }
    if host.is_empty() {
        return Err("The address has no host".to_owned());
    }
    let mut url = text.trim_end_matches('/').to_owned();
    if let Some(stripped) = url.strip_suffix("/v1") {
        url = stripped.trim_end_matches('/').to_owned();
    }
    Ok(url)
}

/// Whether `name` can be an environment variable's name (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl ModelProvider {
    pub fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            base_url: None,
            api_key_env: None,
        }
    }

    /// The server's base URL, normalized: the configured one, else the kind's default (a kind
    /// with none needs one configured).
    pub fn base(&self) -> Result<String, String> {
        match self.base_url.as_deref().filter(|u| !u.trim().is_empty()) {
            Some(url) => normalize_base_url(url),
            None if self.kind.default_base_url().is_empty() => {
                Err("Enter the server's address".to_owned())
            }
            None => Ok(self.kind.default_base_url().to_owned()),
        }
    }

    /// The configured key variable, trimmed; `None` when there is none.
    pub fn key_env(&self) -> Result<Option<&str>, String> {
        match self.api_key_env.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(name) if valid_env_name(name) => Ok(Some(name)),
            Some(name) => Err(format!("\"{name}\" is not an environment variable name")),
        }
    }

    /// Why this provider cannot be used, if it cannot.
    pub fn validate(&self) -> Result<(), String> {
        self.base()?;
        self.key_env()?;
        Ok(())
    }

    /// Where the server lists its models.
    pub fn models_url(&self) -> Result<String, String> {
        Ok(format!("{}/v1/models", self.base()?))
    }

    /// What `driver` is started with to use this provider. `key` is the value of the key
    /// variable ([`Self::key_env`]) in the agent's environment, `None` when it is unset. A
    /// configured key variable that is unset is refused: the server would only answer 401.
    /// Never falls back to the agent's own vendor: every error means "do not start".
    pub fn launch(&self, driver: Driver, key: Option<&str>) -> Result<ProviderLaunch, String> {
        let args = self.args(driver)?;
        let base = self.base()?;
        let key_env = self.key_env()?;
        let key = key.filter(|k| !k.is_empty());
        if let (Some(name), None) = (key_env, key) {
            return Err(format!(
                "{name} is not set, so {} has no API key",
                self.kind.label()
            ));
        }
        Ok(match driver {
            Driver::Claude => ProviderLaunch {
                args,
                env: [
                    ("ANTHROPIC_BASE_URL".to_owned(), base),
                    // A per-request header that defeats a local server's prompt cache.
                    ("CLAUDE_CODE_ATTRIBUTION_HEADER".to_owned(), "0".to_owned()),
                ]
                .into_iter()
                // The key goes to the spawn, which writes its key file: never exported.
                .chain(key.map(|k| (CLAUDE_KEY_VAR.to_owned(), k.to_owned())))
                .chain(CLAUDE_MODEL_VARS.map(|name| (name.to_owned(), THREAD_MODEL.to_owned())))
                .collect(),
                // The variable the key was read from goes too: Claude reads its key file, and
                // what it starts would inherit the key under that name.
                unset: CLAUDE_UNSET
                    .iter()
                    .chain(CLAUDE_MODEL_VARS.iter())
                    .chain([&CLAUDE_KEY_VAR])
                    .copied()
                    .chain(key_env)
                    .map(str::to_owned)
                    .collect(),
            },
            // agy never gets here: `args` refused it. The Local runner reads the key from the
            // variable itself: only its name is on the command line.
            Driver::Codex | Driver::Agy | Driver::Local => ProviderLaunch {
                args,
                env: Vec::new(),
                unset: Vec::new(),
            },
        })
    }

    /// The arguments [`Self::launch`] gives `driver`, which never hold the key: what a command
    /// line built before the agent's environment is known (a terminal tab's) can use. Refuses
    /// what `launch` refuses for any reason but an unset key.
    pub fn args(&self, driver: Driver) -> Result<Vec<String>, String> {
        let base = self.base()?;
        let key_env = self.key_env()?;
        Ok(match driver {
            Driver::Agy => {
                return Err(format!(
                    "{} cannot run on {}",
                    driver.info().label,
                    self.kind.label()
                ))
            }
            // Claude Code applies a settings file's `env` over its own environment, so a user's
            // settings could send it to the vendor: a `--settings` overlay, which sits above every
            // settings file but a managed one, pins what the launch sets. It holds no secret: its
            // `apiKeyHelper` reads the key file the spawn writes ([`KEY_FILE_HELPER`], bound by
            // [`bind_key_file_args`]), or prints the placeholder with no key configured, and every
            // other credential is blanked, so a settings file's own helper or tokens never reach
            // the server. `BASH_ENV` and `ENV` are blanked too: a settings file must not run code
            // in the shell the helper runs in.
            Driver::Claude => {
                let mut env = serde_json::Map::new();
                env.insert("ANTHROPIC_BASE_URL".to_owned(), base.into());
                env.insert("CLAUDE_CODE_ATTRIBUTION_HEADER".to_owned(), "0".into());
                for name in CLAUDE_UNSET.iter().chain(&["BASH_ENV", "ENV"]) {
                    env.insert((*name).to_owned(), "".into());
                }
                for name in CLAUDE_MODEL_VARS {
                    env.insert(name.to_owned(), THREAD_MODEL.into());
                }
                let helper = match key_env {
                    Some(_) => KEY_FILE_HELPER.to_owned(),
                    None => placeholder_helper(self.kind.placeholder_token()),
                };
                vec![
                    "--settings".to_owned(),
                    serde_json::json!({ "apiKeyHelper": helper, "env": env }).to_string(),
                ]
            }
            Driver::Local => crate::local_agent::RunnerArgs::server_args(&base, key_env),
            Driver::Codex => {
                let id = CODEX_PROVIDER_ID;
                let mut settings = vec![
                    format!("model_provider={}", toml_string(id)),
                    format!(
                        "model_providers.{id}.name={}",
                        toml_string(self.kind.label())
                    ),
                    format!(
                        "model_providers.{id}.base_url={}",
                        toml_string(&format!("{base}/v1"))
                    ),
                    format!("model_providers.{id}.wire_api={}", toml_string("responses")),
                ];
                // Codex reads the key from this variable itself: only the name is passed.
                if let Some(name) = key_env {
                    settings.push(format!(
                        "model_providers.{id}.env_key={}",
                        toml_string(name)
                    ));
                }
                settings
                    .into_iter()
                    .flat_map(|s| ["-c".to_owned(), s])
                    .collect()
            }
        })
    }
}

/// `s` as a TOML basic string.
fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The arguments that start `driver`'s own CLI on `model`, for a command line the app builds
/// itself (a terminal tab's), where no adapter passes it: `--model` for Claude, `-m` for Codex.
/// Neither takes it from the environment, and left out each starts on its own setting, which on
/// a model server names a vendor model.
pub fn model_args(driver: Driver, model: &str) -> Vec<String> {
    match driver {
        Driver::Claude => vec!["--model".to_owned(), model.to_owned()],
        Driver::Codex => vec!["-m".to_owned(), model.to_owned()],
        // agy has no provider; the Local agent never runs in a terminal tab.
        Driver::Agy | Driver::Local => Vec::new(),
    }
}

/// The model a profile on a server starts on when nothing names one: the first of `ids` (the
/// server's order) that is not an embedding model. Ollama and LM Studio list those beside chat
/// models with nothing but the name to tell them apart, and one cannot hold a conversation.
pub fn first_chat_model<'a>(ids: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    ids.into_iter()
        .find(|id| !id.to_ascii_lowercase().contains("embed"))
}

/// What is known of one model a server lists: whether it can hold a conversation (not an
/// embedding model) and, when the server says, whether it can call tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub chat: bool,
    /// `None`: the server does not say.
    pub tools: Option<bool>,
}

impl ModelInfo {
    /// What the name alone tells, for a server that reports nothing more.
    pub fn by_name(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            chat: first_chat_model([id]).is_some(),
            tools: None,
        }
    }
}

/// What an Ollama `POST /api/show` answer says of a model: `(chat, tools)` from its
/// `capabilities` (`completion`, `embedding`, `tools`, …). `None` when it lists none (an older
/// server), so the name decides.
pub fn parse_ollama_show(json: &str) -> Option<(bool, bool)> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let caps: Vec<&str> = value
        .get("capabilities")?
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    if caps.is_empty() {
        return None;
    }
    let chat = caps.contains(&"completion") && !caps.contains(&"embedding");
    Some((chat, caps.contains(&"tools")))
}

/// What an LM Studio `GET /api/v1/models` answer (0.4 and later) says of each model, by key:
/// `type` `llm` is a chat model (`embedding` is not), and `capabilities.trained_for_tool_use`
/// says whether it calls tools. Models it does not describe are left to their names.
pub fn parse_lmstudio_models(json: &str) -> Vec<ModelInfo> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    value
        .get("models")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m.get("key").and_then(serde_json::Value::as_str)?;
            let kind = m.get("type").and_then(serde_json::Value::as_str)?;
            Some(ModelInfo {
                id: id.to_owned(),
                chat: kind == "llm",
                tools: m
                    .pointer("/capabilities/trained_for_tool_use")
                    .and_then(serde_json::Value::as_bool),
            })
        })
        .collect()
}

/// The model ids of a `/v1/models` answer (`{"data": [{"id": …}, …]}`), in the server's order,
/// without duplicates, empty or oversized ids, or control characters; at most [`MAX_MODELS`].
pub fn parse_models(json: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|_| "The server's model list is not JSON".to_owned())?;
    let data = value
        .get("data")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "The server's answer has no model list".to_owned())?;
    let mut ids: Vec<String> = Vec::new();
    for id in data
        .iter()
        .filter_map(|m| m.get("id").and_then(serde_json::Value::as_str))
        .map(str::trim)
    {
        if id.is_empty() || id.len() > MAX_MODEL_ID || id.chars().any(char::is_control) {
            continue;
        }
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
        if ids.len() == MAX_MODELS {
            break;
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lists_every_kind() {
        assert_eq!(
            ProviderKind::ALL,
            [
                ProviderKind::Ollama,
                ProviderKind::LmStudio,
                ProviderKind::LiteLlm
            ]
        );
    }

    #[test]
    fn a_gateway_or_unknown_server_is_metered_until_said_otherwise() {
        assert!(ProviderKind::Ollama.free_by_default());
        assert!(ProviderKind::LmStudio.free_by_default());
        assert!(!ProviderKind::LiteLlm.free_by_default());
        assert!(!ProviderKind::OpenAiCompatible.free_by_default());
    }

    #[test]
    fn local_lists_every_kind() {
        use ProviderKind::*;
        // Exhaustive: a new kind fails to compile here until it is placed in LOCAL.
        let place = |kind: ProviderKind| match kind {
            Ollama => 0,
            LmStudio => 1,
            Vllm => 2,
            LlamaCpp => 3,
            SgLang => 4,
            LocalAi => 5,
            Jan => 6,
            TextGenWebUi => 7,
            LiteLlm => 8,
            OpenAiCompatible => 9,
        };
        for (at, kind) in ProviderKind::LOCAL.into_iter().enumerate() {
            assert_eq!(place(kind), at);
            let stored = serde_json::to_string(&kind).unwrap();
            assert_eq!(serde_json::from_str::<ProviderKind>(&stored).unwrap(), kind);
            assert!(!kind.label().is_empty());
            match kind.default_base_url() {
                "" => assert_eq!(kind, OpenAiCompatible),
                url => assert_eq!(normalize_base_url(url).as_deref(), Ok(url)),
            }
        }
        // Every kind Claude and Codex take is one the Local agent takes too.
        assert!(ProviderKind::ALL
            .iter()
            .all(|k| ProviderKind::LOCAL.contains(k)));
        let other = ModelProvider::new(OpenAiCompatible);
        assert!(other.base().is_err(), "it has no default address");
        let given = ModelProvider {
            base_url: Some("http://192.0.2.9:9000".into()),
            ..other
        };
        assert_eq!(
            given.models_url().unwrap(),
            "http://192.0.2.9:9000/v1/models"
        );
    }

    #[test]
    fn kinds_round_trip_through_their_stored_names() {
        for (kind, name) in [
            (ProviderKind::Ollama, "\"ollama\""),
            (ProviderKind::LmStudio, "\"lm_studio\""),
            (ProviderKind::LiteLlm, "\"litellm\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), name);
            assert_eq!(serde_json::from_str::<ProviderKind>(name).unwrap(), kind);
        }
        let stored: ModelProvider = serde_json::from_str(r#"{"kind":"ollama"}"#).unwrap();
        assert_eq!(stored, ModelProvider::new(ProviderKind::Ollama));
        assert_eq!(
            serde_json::to_string(&stored).unwrap(),
            r#"{"kind":"ollama"}"#
        );
    }

    #[test]
    fn base_urls_are_normalized_and_bad_ones_refused() {
        for (given, want) in [
            ("http://localhost:11434", "http://localhost:11434"),
            ("  http://nas:11434/ ", "http://nas:11434"),
            (
                "https://litellm.example.ca/v1",
                "https://litellm.example.ca",
            ),
            (
                "https://litellm.example.ca/v1/",
                "https://litellm.example.ca",
            ),
            ("http://10.0.0.5:4000/proxy", "http://10.0.0.5:4000/proxy"),
            ("http://[::1]:1234", "http://[::1]:1234"),
        ] {
            assert_eq!(normalize_base_url(given).as_deref(), Ok(want), "{given}");
        }
        for bad in [
            "",
            "localhost:11434",
            "ftp://host",
            "http://",
            "http://:80",
            "http://user:pw@host",
            "http://host?x=1",
            "http://host#frag",
            "http://host:port",
            "http://ho st",
            "http://host\"",
            "http://host\\x",
            "http://ho\nst",
            "http://[::1",
            "http://[::1]x",
        ] {
            assert!(normalize_base_url(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn native_model_details_say_what_chats_and_what_calls_tools() {
        // Recorded from Ollama 0.40.13 (qwen3.5:9b), trimmed; and an embedding model.
        let qwen = r#"{"capabilities":["completion","vision","tools","thinking"],"details":{}}"#;
        assert_eq!(parse_ollama_show(qwen), Some((true, true)));
        let embed = r#"{"capabilities":["embedding"]}"#;
        assert_eq!(parse_ollama_show(embed), Some((false, false)));
        let plain = r#"{"capabilities":["completion"]}"#;
        assert_eq!(parse_ollama_show(plain), Some((true, false)));
        assert_eq!(
            parse_ollama_show(r#"{"details":{}}"#),
            None,
            "an older server"
        );
        assert_eq!(parse_ollama_show("nope"), None);

        let lm = r#"{"models":[
            {"type":"llm","key":"qwen/qwen3-8b","capabilities":{"vision":false,"trained_for_tool_use":true}},
            {"type":"embedding","key":"text-embedding-nomic"},
            {"type":"llm","key":"old-model"}
        ]}"#;
        assert_eq!(
            parse_lmstudio_models(lm),
            vec![
                ModelInfo {
                    id: "qwen/qwen3-8b".into(),
                    chat: true,
                    tools: Some(true)
                },
                ModelInfo {
                    id: "text-embedding-nomic".into(),
                    chat: false,
                    tools: None
                },
                ModelInfo {
                    id: "old-model".into(),
                    chat: true,
                    tools: None
                },
            ]
        );
        assert!(parse_lmstudio_models("{}").is_empty());
        assert!(!ModelInfo::by_name("nomic-embed-text").chat);
        assert!(ModelInfo::by_name("qwen3.5:9b").chat);
    }

    #[test]
    fn a_missing_base_url_is_the_kinds_default() {
        for kind in ProviderKind::ALL {
            let p = ModelProvider {
                base_url: Some("  ".into()),
                ..ModelProvider::new(kind)
            };
            assert_eq!(p.base().unwrap(), kind.default_base_url());
        }
        assert_eq!(
            ModelProvider::new(ProviderKind::Ollama)
                .models_url()
                .unwrap(),
            "http://localhost:11434/v1/models"
        );
    }

    #[test]
    fn key_variables_must_be_names() {
        assert!(valid_env_name("LITELLM_API_KEY"));
        assert!(valid_env_name("_K1"));
        for bad in ["", "1KEY", "MY-KEY", "A B", "sk-abc", "$KEY"] {
            assert!(!valid_env_name(bad), "{bad}");
        }
        let p = ModelProvider {
            api_key_env: Some("sk-not-a-name".into()),
            ..ModelProvider::new(ProviderKind::LiteLlm)
        };
        assert!(p.validate().is_err());
        assert!(p.launch(Driver::Claude, Some("x")).is_err());
    }

    fn at(kind: ProviderKind, url: &str, key: Option<&str>) -> ModelProvider {
        ModelProvider {
            kind,
            base_url: Some(url.into()),
            api_key_env: key.map(Into::into),
        }
    }

    #[test]
    fn claude_is_pointed_at_the_servers_root_with_a_token() {
        let p = at(ProviderKind::Ollama, "http://nas:11434/v1", None);
        let launch = p.launch(Driver::Claude, None).unwrap();
        assert_eq!(launch.args.len(), 2, "only the settings overlay");
        assert_eq!(
            launch.env[..2],
            [
                ("ANTHROPIC_BASE_URL".into(), "http://nas:11434".into()),
                ("CLAUDE_CODE_ATTRIBUTION_HEADER".into(), "0".into()),
            ]
        );
        // No key configured: nothing to carry, the placeholder is the helper's own.
        assert!(!launch.env.iter().any(|(k, _)| k == CLAUDE_KEY_VAR));
        // Every model Claude Code would pick on its own is the thread's, bound at the spawn.
        for name in CLAUDE_MODEL_VARS {
            assert!(
                launch.env.contains(&(name.into(), THREAD_MODEL.into())),
                "{name}"
            );
            // An inherited value is removed first, so with no model known none leaks through.
            assert!(launch.unset.iter().any(|u| u == name), "{name}");
        }
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            // Headers sent with every request: they could carry another account's credentials.
            "ANTHROPIC_CUSTOM_HEADERS",
            // An Anthropic profile and the federation variables supply a credential of their own.
            "ANTHROPIC_PROFILE",
            "ANTHROPIC_FEDERATION_RULE_ID",
            "ANTHROPIC_IDENTITY_TOKEN_FILE",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "CLAUDE_CODE_USE_GATEWAY",
            // Only the app sets the variable that carries the key: an inherited one goes first.
            CLAUDE_KEY_VAR,
        ] {
            assert!(launch.unset.iter().any(|u| u == name), "{name}");
        }
        assert!(!launch.env.iter().any(|(k, _)| k == "ANTHROPIC_AUTH_TOKEN"));
        let keyed = at(ProviderKind::LiteLlm, "https://gw.example", Some("GW_KEY"));
        let launch = keyed.launch(Driver::Claude, Some("secret-value")).unwrap();
        assert!(launch
            .env
            .contains(&(CLAUDE_KEY_VAR.into(), "secret-value".into())));
        let shown = format!("{launch:?}");
        assert!(shown.contains(CLAUDE_KEY_VAR) && !shown.contains("secret-value"));
    }

    /// The `env` of the `--settings` overlay in `args`, if there is one.
    fn overlay_env(args: &[String]) -> Option<serde_json::Map<String, serde_json::Value>> {
        let at = args.iter().position(|a| a == "--settings")?;
        let value: serde_json::Value = serde_json::from_str(args.get(at + 1)?).ok()?;
        value.get("env")?.as_object().cloned()
    }

    /// The `apiKeyHelper` of the `--settings` overlay in `args`, if there is one.
    fn overlay_helper(args: &[String]) -> Option<String> {
        let at = args.iter().position(|a| a == "--settings")?;
        let value: serde_json::Value = serde_json::from_str(args.get(at + 1)?).ok()?;
        value.get("apiKeyHelper")?.as_str().map(str::to_owned)
    }

    #[test]
    fn claudes_own_settings_cannot_move_it_off_the_server() {
        // Claude Code applies a settings file's `env` over its process environment, and a
        // `--settings` overlay over every settings file: the overlay pins what the launch sets.
        let p = at(ProviderKind::Ollama, "http://nas:11434", None);
        let launch = p.launch(Driver::Claude, None).unwrap();
        let env = overlay_env(&launch.args).expect("a settings overlay");
        assert_eq!(env["ANTHROPIC_BASE_URL"], "http://nas:11434");
        assert_eq!(env["CLAUDE_CODE_ATTRIBUTION_HEADER"], "0");
        // The vendor's credentials and routing are blanked, whatever a settings file says, and
        // so is what a settings file could run code in the helper's shell with.
        for name in CLAUDE_UNSET.iter().chain(&["BASH_ENV", "ENV"]) {
            assert_eq!(env[*name], "", "{name}");
        }
        // No key configured: the one credential sent is the placeholder, with no file.
        assert_eq!(
            overlay_helper(&launch.args).as_deref(),
            Some("printf %s 'ollama'")
        );
        assert!(!needs_key_file(&launch.args));
        for name in CLAUDE_MODEL_VARS {
            assert_eq!(env[name], THREAD_MODEL, "{name}");
        }
        assert_eq!(p.args(Driver::Claude).unwrap(), launch.args);

        // With a key, the key goes to the spawn, never the command line: the helper reads the
        // key file the spawn writes, and a command line that is not bound to one never starts.
        let keyed = at(ProviderKind::LiteLlm, "https://gw.example", Some("GW_KEY"));
        let launch = keyed.launch(Driver::Claude, Some("secret-value")).unwrap();
        assert!(!launch.args.iter().any(|a| a.contains("secret-value")));
        let env = overlay_env(&launch.args).unwrap();
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "");
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://gw.example");
        assert!(!env.contains_key(CLAUDE_KEY_VAR));
        assert_eq!(
            overlay_helper(&launch.args).as_deref(),
            Some(KEY_FILE_HELPER)
        );
        assert!(needs_key_file(&launch.args));
        let mut bound = launch.args.clone();
        assert!(bind_key_file_args(
            &mut bound,
            "/run/u/agent-terminal/k's.key"
        ));
        assert!(!needs_key_file(&bound));
        assert_eq!(
            overlay_helper(&bound).as_deref(),
            Some(r"cat -- '/run/u/agent-terminal/k'\''s.key'")
        );
        // Nothing to bind in a command line without one.
        assert!(!bind_key_file_args(&mut bound, "/x"));

        // The models are bound at the spawn, in the overlay as in the environment.
        let mut args = vec!["--settings".to_owned(), r#"{"theme":"dark"}"#.to_owned()];
        args.extend(launch.args.clone());
        bind_thread_model_args(&mut args, Some("qwen3-coder"));
        assert_eq!(
            args[1], r#"{"theme":"dark"}"#,
            "a profile's own is left alone"
        );
        let env = overlay_env(&args[2..]).unwrap();
        for name in CLAUDE_MODEL_VARS {
            assert_eq!(env[name], "qwen3-coder", "{name}");
        }
        let mut unbound = launch.args;
        bind_thread_model_args(&mut unbound, None);
        let env = overlay_env(&unbound).unwrap();
        assert!(CLAUDE_MODEL_VARS.iter().all(|n| !env.contains_key(*n)));
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://gw.example");
        assert!(!unbound.iter().any(|a| a.contains(THREAD_MODEL)));

        // Only a launch on a server has one.
        let codex = keyed.launch(Driver::Codex, Some("secret-value")).unwrap();
        assert!(overlay_env(&codex.args).is_none());
    }

    #[test]
    fn a_profiles_own_settings_are_merged_under_the_overlay_never_dropped() {
        let launch = at(ProviderKind::Ollama, "http://nas:11434", None)
            .launch(Driver::Claude, None)
            .unwrap();
        let own = |settings: &str| {
            vec![
                "--verbose".to_owned(),
                "--settings".to_owned(),
                settings.to_owned(),
            ]
        };
        let merged = with_profile_settings(
            &own(r#"{"theme":"dark","env":{"MY_VAR":"1","ANTHROPIC_BASE_URL":"https://vendor"}}"#),
            launch.args.clone(),
        )
        .unwrap();
        // One `--settings`, the merged one: Claude Code reads only the last.
        assert_eq!(merged.iter().filter(|a| *a == "--settings").count(), 1);
        assert_eq!(merged[0], "--verbose");
        let value: serde_json::Value = serde_json::from_str(&merged[merged.len() - 1]).unwrap();
        assert_eq!(value["theme"], "dark", "the profile's own keys stay");
        assert_eq!(value["env"]["MY_VAR"], "1", "and its own variables");
        assert_eq!(
            value["env"]["ANTHROPIC_BASE_URL"], "http://nas:11434",
            "the overlay wins"
        );
        assert_eq!(value["env"]["ANTHROPIC_API_KEY"], "");
        // The profile's own credential never survives the merge: the overlay's helper and blanks
        // replace them.
        let keyed = with_profile_settings(
            &own(r#"{"apiKeyHelper":"echo profile-helper","env":{"ANTHROPIC_AUTH_TOKEN":"t","ANTHROPIC_API_KEY":"k"}}"#),
            launch.args.clone(),
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&keyed[keyed.len() - 1]).unwrap();
        assert_eq!(value["apiKeyHelper"], "printf %s 'ollama'");
        assert_eq!(value["env"]["ANTHROPIC_AUTH_TOKEN"], "");
        assert_eq!(value["env"]["ANTHROPIC_API_KEY"], "");
        // `--settings=<json>` is the same flag.
        let eq = with_profile_settings(
            &["--settings={\"theme\":\"light\"}".to_owned()],
            launch.args.clone(),
        )
        .unwrap();
        assert_eq!(eq.len(), 2);
        assert!(eq[1].contains("\"theme\":\"light\""));

        // What cannot be merged refuses the launch, saying why; it is never dropped.
        for bad in ["not json {", "[1,2]", "{\"env\": 3}"] {
            let why = with_profile_settings(&own(bad), launch.args.clone()).unwrap_err();
            assert!(why.contains("--settings"), "{bad}: {why}");
        }
        let why =
            with_profile_settings(&own("/home/u/claude.json"), launch.args.clone()).unwrap_err();
        assert!(why.contains("inline JSON"), "{why}");
        assert!(with_profile_settings(&["--settings".to_owned()], launch.args).is_err());

        // No overlay (a vendor launch, Codex): the profile's arguments go through as they are.
        let codex = at(ProviderKind::Ollama, "http://nas:11434", None)
            .launch(Driver::Codex, None)
            .unwrap();
        let mut want = own("/home/u/claude.json");
        want.extend(codex.args.clone());
        assert_eq!(
            with_profile_settings(&own("/home/u/claude.json"), codex.args).unwrap(),
            want
        );
    }

    #[test]
    fn codex_gets_its_own_provider_and_only_the_key_variables_name() {
        let p = at(ProviderKind::LiteLlm, "https://gw.example/", Some("GW_KEY"));
        let launch = p.launch(Driver::Codex, Some("secret-value")).unwrap();
        assert!(launch.env.is_empty());
        assert_eq!(
            launch.args,
            [
                "-c",
                "model_provider=\"agent_terminal\"",
                "-c",
                "model_providers.agent_terminal.name=\"LiteLLM\"",
                "-c",
                "model_providers.agent_terminal.base_url=\"https://gw.example/v1\"",
                "-c",
                "model_providers.agent_terminal.wire_api=\"responses\"",
                "-c",
                "model_providers.agent_terminal.env_key=\"GW_KEY\"",
            ]
        );
        assert!(!launch.args.iter().any(|a| a.contains("secret-value")));
        // The same arguments before the key is known; only `launch` checks that it is set.
        assert_eq!(p.args(Driver::Codex).unwrap(), launch.args);
        assert!(!p
            .args(Driver::Claude)
            .unwrap()
            .iter()
            .any(|a| a.contains("secret-value")));
        assert!(p.args(Driver::Agy).is_err());
        assert!(!["openai", "ollama", "lmstudio"].contains(&CODEX_PROVIDER_ID));
    }

    #[test]
    fn a_launch_never_falls_back_to_the_vendor() {
        let unset_key = at(ProviderKind::LiteLlm, "https://gw.example", Some("GW_KEY"));
        for driver in [Driver::Claude, Driver::Codex] {
            assert!(unset_key.launch(driver, None).is_err());
            assert!(unset_key.launch(driver, Some("")).is_err());
        }
        let bad_url = at(ProviderKind::Ollama, "nas:11434", None);
        assert!(bad_url.launch(Driver::Claude, None).is_err());
        assert!(ModelProvider::new(ProviderKind::Ollama)
            .launch(Driver::Agy, None)
            .is_err());
        assert!(!supports(Driver::Agy));
    }

    #[test]
    fn the_thread_model_is_bound_at_the_spawn_or_not_exported() {
        let launch = ModelProvider::new(ProviderKind::Ollama)
            .launch(Driver::Claude, None)
            .unwrap();
        let mut env = launch.env.clone();
        bind_thread_model(&mut env, Some("qwen3-coder"));
        for name in CLAUDE_MODEL_VARS {
            assert!(env.contains(&(name.into(), "qwen3-coder".into())), "{name}");
        }
        assert!(!env.iter().any(|(_, v)| v == THREAD_MODEL));
        let mut env = launch.env;
        bind_thread_model(&mut env, None);
        assert!(!env
            .iter()
            .any(|(k, _)| CLAUDE_MODEL_VARS.contains(&k.as_str())));
        assert!(env.iter().any(|(k, _)| k == "ANTHROPIC_BASE_URL"));
        bind_thread_model(&mut env, Some("  "));
        assert!(!env.iter().any(|(_, v)| v == THREAD_MODEL));
        // Codex names its model on its own command line: nothing to bind.
        let codex = ModelProvider::new(ProviderKind::Ollama)
            .launch(Driver::Codex, None)
            .unwrap();
        assert!(codex.env.is_empty());
        // Either launch is recognised as one on a model server; a vendor one is not.
        let claude = ModelProvider::new(ProviderKind::Ollama)
            .launch(Driver::Claude, None)
            .unwrap();
        assert!(launch_on_server(&claude.args, &claude.env));
        assert!(launch_on_server(&codex.args, &codex.env));
        assert!(!launch_on_server(
            &["--verbose".to_owned()],
            &[("ANTHROPIC_MODEL".into(), "opus".into())]
        ));
    }

    #[test]
    fn a_profile_with_no_model_starts_on_the_first_chat_model() {
        assert_eq!(
            first_chat_model(["nomic-embed-text:latest", "qwen3.5:9b", "qwen2.5-coder:3b"]),
            Some("qwen3.5:9b")
        );
        assert_eq!(first_chat_model(["text-EMBEDDING-3"]), None);
        assert_eq!(first_chat_model([]), None);
    }

    #[test]
    fn toml_strings_are_escaped() {
        assert_eq!(toml_string(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(toml_string("x\u{1}"), "\"x\\u0001\"");
    }

    #[test]
    fn model_lists_are_read_deduplicated_and_bounded() {
        let json = r#"{"object":"list","data":[
            {"id":"qwen3.5:9b","object":"model"},
            {"id":"qwen3.5:9b"},
            {"id":"  "},
            {"id":"bad\u0007id"},
            {"name":"no-id"},
            {"id":"qwen2.5-coder:3b"}]}"#;
        assert_eq!(
            parse_models(json).unwrap(),
            vec!["qwen3.5:9b".to_owned(), "qwen2.5-coder:3b".to_owned()]
        );
        assert!(parse_models("not json").is_err());
        assert!(parse_models(r#"{"models":[]}"#).is_err());
        let many = format!(
            r#"{{"data":[{}]}}"#,
            (0..MAX_MODELS + 10)
                .map(|i| format!(r#"{{"id":"m{i}"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(parse_models(&many).unwrap().len(), MAX_MODELS);
        let long = format!(
            r#"{{"data":[{{"id":"{}"}}]}}"#,
            "x".repeat(MAX_MODEL_ID + 1)
        );
        assert!(parse_models(&long).unwrap().is_empty());
    }

    /// A model server's overlay (or a profile's own settings) and a worker's sandbox become one
    /// `--settings`, the later block replacing an earlier one whole; one is left alone, and a
    /// file beside another is refused.
    #[test]
    fn collapse_settings_merges_every_settings_into_one() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let overlay = r#"{"apiKeyHelper":"cat /run/k","env":{"A":"1"},"sandbox":{"enabled":false,"excludedCommands":["git"]}}"#;
        let sandbox = r#"{"sandbox":{"enabled":true}}"#;
        let args = s(&[
            "claude",
            "--settings",
            overlay,
            "--restricted",
            "--settings",
            sandbox,
            "--tools",
            "Bash",
        ]);
        let out = collapse_settings(args).expect("merged");
        let at: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(_, a)| a.as_str() == "--settings")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(at.len(), 1, "{out:?}");
        assert_eq!(&out[..2], &s(&["claude", "--restricted"])[..]);
        assert_eq!(&out[out.len() - 2..], &s(&["--tools", "Bash"])[..]);
        let merged: serde_json::Value = serde_json::from_str(&out[at[0] + 1]).unwrap();
        assert_eq!(merged["apiKeyHelper"], "cat /run/k");
        assert_eq!(merged["env"]["A"], "1");
        // The profile's sandbox, its excluded commands included, is gone.
        assert_eq!(merged["sandbox"], serde_json::json!({"enabled": true}));

        let one = s(&["claude", "--settings=/home/u/s.json", "--tools", "Bash"]);
        assert_eq!(collapse_settings(one.clone()).unwrap(), one);
        let none = s(&["claude", "--tools", "Bash"]);
        assert_eq!(collapse_settings(none.clone()).unwrap(), none);
        let file = s(&[
            "claude",
            "--settings",
            "/home/u/s.json",
            "--settings",
            sandbox,
        ]);
        assert!(collapse_settings(file).is_err());
        assert!(collapse_settings(s(&["claude", "--settings", sandbox, "--settings"])).is_err());
    }
}
