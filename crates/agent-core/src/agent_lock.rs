use serde_json::{json, Map, Value};

pub const LOCK_ARG: &str = "--agent-lock";
pub const READY: &str = "the agent lock holds";
pub const HELPER_PATH: &str = "/run/agent-terminal/helper";
pub const CONNECT_PORTS: [u16; 2] = [443, DNS_PORT];
pub const DNS_PORT: u16 = 53;

pub const PRIVATE_FOLDERS: &[&str] = &[
    ".cargo",
    ".npm",
    ".cache",
    ".rustup",
    ".nvm",
    ".bun",
    ".deno",
    ".yarn",
    ".pnpm-store",
    ".local/share/pnpm",
    ".local/share/uv",
    ".local/share/virtualenv",
    ".node-gyp",
    "go",
    ".gradle",
    ".m2",
    ".ivy2",
    ".sbt",
    ".nuget",
    ".dotnet",
    ".gem",
    ".bundle",
    ".composer",
    ".pub-cache",
];
pub const PRIVATE_FOLDERS_ALWAYS: usize = 3;

const VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "RUSTFLAGS",
    "GOPATH",
    "GOROOT",
    "GOBIN",
    "NVM_DIR",
    "NVM_BIN",
    "NODE_PATH",
    "PNPM_HOME",
    "BUN_INSTALL",
    "DENO_DIR",
    "JAVA_HOME",
    "VIRTUAL_ENV",
    "PYENV_ROOT",
    "PKG_CONFIG_PATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_DIRS",
    "API_TIMEOUT_MS",
    "MAX_THINKING_TOKENS",
    "DISABLE_TELEMETRY",
    "DISABLE_ERROR_REPORTING",
    "CLAUDE_CONFIG_DIR",
];
const CLAUDE_VARIABLES: &[&str] = &[
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR",
    "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    "CLAUDE_CODE_DISABLE_1M_CONTEXT",
    "CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING",
    "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
    "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
    "CLAUDE_CODE_EFFORT_LEVEL",
    "CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];
const VARIABLE_PREFIX: &str = "LC_";
pub const SIGN_IN_VARIABLES: [&str; 3] = [
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

pub const CONFIG_SHOWN: [&str; 7] = [
    "CLAUDE.md",
    "rules",
    "skills",
    "agents",
    "commands",
    "output-styles",
    "hooks",
];
const SIGN_IN_KEYS: [&str; 5] = [
    "accessToken",
    "expiresAt",
    "scopes",
    "subscriptionType",
    "rateLimitTier",
];
const STATE_KEYS: [&str; 7] = [
    "hasCompletedOnboarding",
    "lastOnboardingVersion",
    "installMethod",
    "migrationVersion",
    "numStartups",
    "firstStartTime",
    "userID",
];
const ACCOUNT_KEYS: [&str; 9] = [
    "accountUuid",
    "organizationUuid",
    "organizationType",
    "organizationRateLimitTier",
    "userRateLimitTier",
    "billingType",
    "seatTier",
    "hasExtraUsageEnabled",
    "subscriptionCreatedAt",
];
const TRUST_KEYS: [&str; 3] = [
    "hasTrustDialogAccepted",
    "hasClaudeMdExternalIncludesApproved",
    "hasClaudeMdExternalIncludesWarningShown",
];
const SETTINGS_KEYS: [&str; 10] = [
    "permissions",
    "model",
    "effortLevel",
    "alwaysThinkingEnabled",
    "language",
    "outputStyle",
    "attribution",
    "includeCoAuthoredBy",
    "respectGitignore",
    "cleanupPeriodDays",
];
const PERMISSION_KEYS: [&str; 5] = [
    "allow",
    "ask",
    "deny",
    "defaultMode",
    "additionalDirectories",
];

pub const SET_VARIABLES: [(&str, &str); 5] = [
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_DISCOVERY_ACROSS_FILESYSTEM", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    ("RUSTC_WRAPPER", ""),
    ("RUSTC_WORKSPACE_WRAPPER", ""),
];

/// Returns whether a locked agent is given an inherited variable.
pub fn keeps_variable(name: &str) -> bool {
    VARIABLES.contains(&name)
        || CLAUDE_VARIABLES.contains(&name)
        || name.starts_with(VARIABLE_PREFIX)
}

/// Returns the one variable Claude would sign in with, if one is set.
pub fn sign_in_variable(value: impl Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    SIGN_IN_VARIABLES
        .into_iter()
        .find_map(|name| Some((name, value(name).filter(|v| !v.is_empty())?)))
}

/// Returns why an agent with these variables cannot run in the lock, if it cannot.
pub fn variables_rule_out(value: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let set = |name: &str| value(name).is_some_and(|v| !v.is_empty());
    if set("ANTHROPIC_BASE_URL") || set(crate::provider::CLAUDE_KEY_VAR) {
        return Some("its profile uses a model server, which the lock does not cover yet");
    }
    [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|name| set(name))
    .then_some("its profile uses a cloud account, whose sign-in the lock hides")
}

/// One step in building the folders a locked agent sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Layer(String),
    Private(String),
    Folder(String),
    Scratch(String),
    Show { from: String, at: String },
    Place { from: String, at: String },
    Open(String),
    Link { to: String, at: String },
    HideFolder(String),
    HideFile(String),
}

impl Step {
    /// Returns the step that shows a path where it is, read-only.
    pub fn show(path: impl Into<String>) -> Self {
        let path = path.into();
        Self::Show {
            from: path.clone(),
            at: path,
        }
    }

    /// Returns where the step's result is seen.
    fn at(&self) -> &String {
        match self {
            Self::Layer(at)
            | Self::Private(at)
            | Self::Folder(at)
            | Self::Scratch(at)
            | Self::Open(at)
            | Self::HideFolder(at)
            | Self::HideFile(at)
            | Self::Show { at, .. }
            | Self::Place { at, .. }
            | Self::Link { at, .. } => at,
        }
    }
}

/// A writable folder and the identity it had when it was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    pub path: String,
    pub device: u64,
    pub inode: u64,
}

impl Pinned {
    /// Returns the value as one argument.
    fn argument(&self) -> String {
        format!("{}:{}:{}", self.device, self.inode, self.path)
    }

    /// Reads a value written by [`Self::argument`].
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, ':');
        Some(Self {
            device: parts.next()?.parse().ok()?,
            inode: parts.next()?.parse().ok()?,
            path: parts.next().filter(|p| p.starts_with('/'))?.to_owned(),
        })
    }
}

/// Everything one locked start is built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub bwrap: String,
    pub folder: String,
    pub empty: String,
    pub steps: Vec<Step>,
    pub writable: Vec<Pinned>,
}

impl Plan {
    /// Returns the command line that starts `command` in the lock, or only checks the lock.
    pub fn argv(&self, command: &[String], check: bool) -> Vec<String> {
        let mut argv = vec![self.bwrap.clone()];
        let mut push = |words: &[&str]| argv.extend(words.iter().map(|w| (*w).to_owned()));
        push(&[
            "--unshare-user",
            "--disable-userns",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--die-with-parent",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
        ]);
        let mut closed = Vec::new();
        for step in &self.steps {
            closed.retain(|path| *path != step.at());
            match step {
                Step::Layer(path) => {
                    push(&["--overlay-src", path, "--tmp-overlay", path]);
                    closed.push(path);
                }
                Step::Private(path) => push(&["--overlay-src", path, "--tmp-overlay", path]),
                Step::Folder(path) | Step::HideFolder(path) => {
                    push(&["--tmpfs", path]);
                    closed.push(path);
                }
                Step::Scratch(path) => push(&["--tmpfs", path]),
                Step::Show { from, at } => push(&["--ro-bind", from, at]),
                Step::Place { from, at } => push(&["--bind", from, at]),
                Step::Open(path) => push(&["--bind", path, path]),
                Step::Link { to, at } => push(&["--symlink", to, at]),
                Step::HideFile(path) => push(&["--ro-bind", &self.empty, path]),
            }
        }
        for path in closed {
            push(&["--remount-ro", path]);
        }
        push(&["--remount-ro", "/", "--chdir", &self.folder, "--"]);
        push(&[HELPER_PATH, LOCK_ARG]);
        if check {
            push(&["--check"]);
        }
        for pinned in &self.writable {
            push(&["--folder", &pinned.argument()]);
        }
        for step in &self.steps {
            match step {
                Step::Private(path) | Step::Scratch(path) | Step::Place { at: path, .. } => {
                    push(&["--memory", path]);
                }
                Step::HideFolder(path) | Step::HideFile(path) => push(&["--hidden", path]),
                _ => {}
            }
        }
        push(&["--"]);
        argv.extend(command.iter().cloned());
        argv
    }
}

/// What the helper inside the lock was told to check and start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Orders {
    pub check: bool,
    pub folders: Vec<Pinned>,
    pub memory: Vec<String>,
    pub hidden: Vec<String>,
    pub command: Vec<String>,
}

impl Orders {
    /// Reads the helper's arguments after [`LOCK_ARG`].
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut orders = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{arg} has no value"));
            match arg.as_str() {
                "--check" => orders.check = true,
                "--folder" => {
                    let pinned = Pinned::parse(&value()?);
                    orders
                        .folders
                        .push(pinned.ok_or("--folder is not a folder's identity")?);
                }
                "--memory" => orders.memory.push(value()?),
                "--hidden" => orders.hidden.push(value()?),
                "--" => {
                    orders.command = args.collect();
                    break;
                }
                _ => return Err(format!("unknown option {arg}")),
            }
        }
        if orders.command.is_empty() || orders.folders.is_empty() {
            return Err("nothing to start".to_owned());
        }
        Ok(orders)
    }

    /// Returns the first writable mount that was not ordered, from `/proc/self/mountinfo`.
    pub fn unexpected_writable(&self, mountinfo: &str) -> Option<String> {
        mounts(mountinfo)
            .into_iter()
            .find(|mount| {
                let at = mount.at.as_str();
                let under = |root: &str| {
                    at == root || at.strip_prefix(root).is_some_and(|r| r.starts_with('/'))
                };
                mount.writable
                    && !self.folders.iter().any(|f| f.path == at)
                    && !self.memory.iter().any(|m| m == at)
                    && !["/proc", "/dev"].into_iter().any(under)
            })
            .map(|mount| mount.at)
    }
}

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub at: String,
    pub writable: bool,
    pub kind: String,
}

/// Undoes the octal escapes of `/proc/self/mountinfo`.
fn unescape(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let code = (bytes[i] == b'\\')
            .then(|| text.get(i + 1..i + 4))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        out.push(code.unwrap_or(bytes[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reads `/proc/self/mountinfo`, the mount shown last at a path winning.
pub fn mounts(mountinfo: &str) -> Vec<Mount> {
    let mut found: Vec<Mount> = Vec::new();
    for line in mountinfo.lines() {
        let Some((own, rest)) = line.split_once(" - ") else {
            continue;
        };
        let mut fields = own.split(' ').skip(4);
        let (Some(at), Some(options), Some(kind)) =
            (fields.next(), fields.next(), rest.split(' ').next())
        else {
            continue;
        };
        let at = unescape(at);
        found.retain(|m| m.at != at);
        found.push(Mount {
            at,
            writable: options.split(',').any(|o| o == "rw"),
            kind: kind.to_owned(),
        });
    }
    found
}

/// Returns the paths of the bound sockets in `/proc/net/unix`.
pub fn bound_sockets(table: &str) -> Vec<&str> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| line.find(" /").map(|at| &line[at + 1..]))
        .collect()
}

/// Returns the folder name Claude keeps a project's sessions under, if it is known.
pub fn claude_project_name(folder: &str) -> Option<String> {
    const LONGEST: usize = 200;
    let name: String = folder
        .encode_utf16()
        .map(|unit| {
            char::from_u32(u32::from(unit))
                .filter(char::is_ascii_alphanumeric)
                .unwrap_or('-')
        })
        .collect();
    (name.len() <= LONGEST).then_some(name)
}

/// Claude's sign-in as a locked agent is given it.
#[derive(Clone, PartialEq, Eq)]
pub struct SignIn {
    pub text: String,
    pub expires_at_ms: Option<i64>,
}

/// Returns an object with only the listed keys of another, objects and lists left out.
fn plain_keys(from: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| Some(((*key).to_owned(), from.get(key)?.clone())))
        .filter(|(_, value)| !value.is_object() && !value.is_array())
        .collect()
}

/// Returns the strings of a JSON list.
fn strings(list: &Value) -> Option<Value> {
    let list = list.as_array()?.iter().filter(|v| v.is_string());
    Some(list.cloned().collect())
}

/// Returns Claude's own sign-in, without what could renew it and without other services'.
pub fn claude_sign_in(text: &str) -> Result<SignIn, &'static str> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| "Claude's sign-in file could not be read")?;
    let own = value
        .get("claudeAiOauth")
        .filter(|own| own.get("accessToken").is_some_and(Value::is_string))
        .ok_or("Claude's sign-in file holds no sign-in")?;
    let mut kept = plain_keys(own, &SIGN_IN_KEYS);
    if let Some(scopes) = own.get("scopes").and_then(strings) {
        kept.insert("scopes".to_owned(), scopes);
    }
    Ok(SignIn {
        expires_at_ms: own.get("expiresAt").and_then(Value::as_i64),
        text: json!({ "claudeAiOauth": kept }).to_string(),
    })
}

/// Returns whether Claude's state file holds an API key it signs in with.
pub fn state_holds_key(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|v| v.get("primaryApiKey").is_some())
}

/// Returns the part of Claude's state file a locked start in `folder` needs.
pub fn claude_state(text: &str, folder: &str) -> Result<String, &'static str> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| "Claude's state file could not be read")?;
    let mut kept = plain_keys(&value, &STATE_KEYS);
    if let Some(account) = value.get("oauthAccount") {
        let account = plain_keys(account, &ACCOUNT_KEYS);
        kept.insert("oauthAccount".to_owned(), account.into());
    }
    if let Some(project) = value.get("projects").and_then(|all| all.get(folder)) {
        let trust = plain_keys(project, &TRUST_KEYS);
        kept.insert("projects".to_owned(), json!({ folder: trust }));
    }
    Ok(Value::Object(kept).to_string())
}

/// Returns the hooks of a settings file that are commands, without any other field.
fn command_hooks(hooks: &Value) -> Option<Value> {
    const HOOK_KEYS: [&str; 4] = ["type", "command", "timeout", "async"];
    let events = hooks.as_object()?.iter().filter_map(|(event, groups)| {
        let groups = groups.as_array()?.iter().filter_map(|group| {
            let commands: Vec<Value> = group
                .get("hooks")?
                .as_array()?
                .iter()
                .filter(|hook| hook.get("type").and_then(Value::as_str) == Some("command"))
                .map(|hook| plain_keys(hook, &HOOK_KEYS).into())
                .collect();
            let mut kept = plain_keys(group, &["matcher"]);
            kept.insert("hooks".to_owned(), commands.into());
            Some(Value::Object(kept))
        });
        Some((event.clone(), groups.collect::<Value>()))
    });
    Some(Value::Object(events.collect()))
}

/// Returns the part of the user's Claude settings a locked agent is given.
pub fn claude_settings(text: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| "Claude's settings file could not be read".to_owned())?;
    let env = value.get("env");
    let set = |name: &str| {
        env.and_then(|env| env.get(name))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    if let Some(why) = variables_rule_out(set) {
        return Err(why.replace("its profile", "Claude's settings file"));
    }
    if sign_in_variable(set).is_some() || value.get("apiKeyHelper").is_some() {
        return Err(
            "Claude's settings file signs in by itself, which the lock does not cover".to_owned(),
        );
    }
    let mut kept = plain_keys(&value, &SETTINGS_KEYS);
    if let Some(permissions) = value.get("permissions") {
        let mut rules = plain_keys(permissions, &PERMISSION_KEYS);
        for key in PERMISSION_KEYS {
            if let Some(list) = permissions.get(key).and_then(strings) {
                rules.insert(key.to_owned(), list);
            }
        }
        kept.insert("permissions".to_owned(), rules.into());
    }
    if let Some(hooks) = value.get("hooks").and_then(command_hooks) {
        kept.insert("hooks".to_owned(), hooks);
    }
    if let Some(env) = env {
        kept.insert("env".to_owned(), plain_keys(env, CLAUDE_VARIABLES).into());
    }
    Ok(Value::Object(kept).to_string())
}

/// Returns a Claude command line with its own sandbox off, which cannot start in the lock.
pub fn claude_arguments(mut argv: Vec<String>) -> Result<Vec<String>, String> {
    argv.push("--settings".to_owned());
    argv.push(r#"{"sandbox":{"enabled":false}}"#.to_owned());
    crate::provider::collapse_settings(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &[&str]) -> Vec<String> {
        text.iter().map(|w| (*w).to_owned()).collect()
    }

    fn plan() -> Plan {
        Plan {
            bwrap: "/usr/bin/bwrap".to_owned(),
            folder: "/home/u/p".to_owned(),
            empty: "/r/empty".to_owned(),
            steps: vec![
                Step::show("/usr"),
                Step::Folder("/run".to_owned()),
                Step::Scratch("/tmp".to_owned()),
                Step::Layer("/home/u".to_owned()),
                Step::Layer("/home/u/.cargo".to_owned()),
                Step::Private("/home/u/.cargo".to_owned()),
                Step::Open("/home/u/p".to_owned()),
                Step::show("/home/u/p/.git/config"),
                Step::HideFolder("/home/u/.ssh".to_owned()),
                Step::HideFile("/home/u/.netrc".to_owned()),
            ],
            writable: vec![Pinned {
                path: "/home/u/p".to_owned(),
                device: 7,
                inode: 42,
            }],
        }
    }

    fn at(argv: &[String], wanted: &[&str]) -> usize {
        argv.windows(wanted.len())
            .position(|w| w.iter().map(String::as_str).eq(wanted.iter().copied()))
            .unwrap_or_else(|| panic!("{wanted:?} is not in {argv:?}"))
    }

    #[test]
    fn only_the_opened_folders_are_bound_writable_and_hiding_comes_last() {
        let argv = plan().argv(&words(&["claude", "--verbose"]), false);
        let binds: Vec<_> = argv
            .windows(3)
            .filter(|w| w[0] == "--bind")
            .map(|w| w[2].as_str())
            .collect();
        assert_eq!(binds, ["/home/u/p"]);
        let hidden = at(&argv, &["--tmpfs", "/home/u/.ssh"]);
        assert!(hidden > at(&argv, &["--bind", "/home/u/p", "/home/u/p"]));
        assert!(at(&argv, &["--ro-bind", "/r/empty", "/home/u/.netrc"]) > hidden);
        for closed in ["/", "/run", "/home/u", "/home/u/.ssh"] {
            assert!(at(&argv, &["--remount-ro", closed]) > hidden);
        }
        assert!(
            !argv
                .windows(2)
                .any(|w| w[0] == "--remount-ro"
                    && ["/tmp", "/home/u/.cargo"].contains(&w[1].as_str()))
        );
        assert!(!argv.iter().any(|a| a == "--share-net" || a == "--dev-bind"));
        assert_eq!(
            &argv[argv.len() - 3..],
            &words(&["--", "claude", "--verbose"])[..]
        );
    }

    #[test]
    fn the_helper_reads_back_what_the_plan_ordered() {
        let argv = plan().argv(&words(&["claude", "--", "--check"]), true);
        let start = at(&argv, &[HELPER_PATH, LOCK_ARG]) + 2;
        let orders = Orders::parse(argv[start..].iter().cloned()).expect("orders");
        assert!(orders.check);
        assert_eq!(orders.folders, plan().writable);
        assert_eq!(orders.memory, words(&["/tmp", "/home/u/.cargo"]));
        assert_eq!(orders.hidden, words(&["/home/u/.ssh", "/home/u/.netrc"]));
        assert_eq!(orders.command, words(&["claude", "--", "--check"]));
        assert!(Orders::parse(words(&["--", "claude"])).is_err());
        assert!(Orders::parse(words(&["--folder", "1:2:rel", "--", "x"])).is_err());
        assert!(Orders::parse(words(&["--folder", "1:2:/p", "--other"])).is_err());
    }

    #[test]
    fn a_writable_mount_nobody_ordered_is_found() {
        let orders = Orders {
            folders: plan().writable,
            memory: words(&["/tmp"]),
            ..Orders::default()
        };
        let good = "1 0 0:1 / / ro - tmpfs tmpfs rw\n\
                    2 1 0:2 / /proc rw - proc proc rw\n\
                    3 1 0:3 / /dev/shm rw - tmpfs tmpfs rw\n\
                    4 1 0:4 / /tmp rw - tmpfs tmpfs rw\n\
                    5 1 0:5 / /home/u ro - overlay overlay rw\n\
                    6 5 0:6 /x /home/u/p rw,nosuid - btrfs /dev/a rw\n";
        assert_eq!(orders.unexpected_writable(good), None);
        let more = format!("{good}7 5 0:7 / /home/u/my\\040files rw - btrfs /dev/a rw\n");
        assert_eq!(
            orders.unexpected_writable(&more).as_deref(),
            Some("/home/u/my files")
        );
        let device_like = format!("{good}7 5 0:7 / /devices rw - btrfs /dev/a rw\n");
        assert!(orders.unexpected_writable(&device_like).is_some());
        let covered = format!("{more}8 5 0:8 / /home/u/my\\040files ro - tmpfs tmpfs rw\n");
        assert_eq!(orders.unexpected_writable(&covered), None);
    }

    #[test]
    fn bound_sockets_are_read_with_spaces_and_abstract_ones_left_out() {
        let table = "Num RefCount Protocol Flags Type St Inode Path\n\
                     0: 2 0 0 1 03 10 /run/a.sock\n\
                     0: 2 0 0 1 03 11 @abstract\n\
                     0: 2 0 0 1 03 12\n\
                     0: 2 0 0 1 03 13 /home/u/a b.sock\n";
        assert_eq!(bound_sockets(table), ["/run/a.sock", "/home/u/a b.sock"]);
    }

    #[test]
    fn inherited_variables_come_from_a_list() {
        for kept in [
            "PATH",
            "HOME",
            "LC_ALL",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_MODEL",
        ] {
            assert!(keeps_variable(kept), "{kept}");
        }
        for dropped in [
            "SSH_AUTH_SOCK",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "LD_PRELOAD",
            "TMPDIR",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_SOMETHING_NEW",
        ] {
            assert!(!keeps_variable(dropped), "{dropped}");
        }
    }

    #[test]
    fn one_sign_in_variable_is_chosen_as_claude_chooses_it() {
        let set = |names: &'static [&'static str]| {
            sign_in_variable(|n| names.contains(&n).then(|| format!("v-{n}")))
        };
        assert_eq!(set(&["PATH"]), None);
        let both = set(&["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"]);
        assert_eq!(both.expect("one").0, "ANTHROPIC_API_KEY");
        assert_eq!(sign_in_variable(|_| Some(String::new())), None);
    }

    #[test]
    fn the_state_copy_holds_nothing_of_other_services_or_projects() {
        let text = json!({
            "userID": "u", "numStartups": 3, "installMethod": {"odd": "s-1"},
            "mcpServers": {"m": {"headers": {"Authorization": "s-2"}}},
            "customApiKeyResponses": {"approved": ["s-3"]},
            "oauthAccount": {"accountUuid": "a", "emailAddress": "s-4"},
            "projects": {
                "/p": {"hasTrustDialogAccepted": true, "mcpServers": {"m": {"env": {"T": "s-5"}}}},
                "/other": {"hasTrustDialogAccepted": true, "s-6": 1}
            }
        });
        let copy = claude_state(&text.to_string(), "/p").expect("copy");
        assert!(!copy.contains("s-"), "{copy}");
        let copy: Value = serde_json::from_str(&copy).expect("json");
        assert_eq!(copy["userID"], "u");
        assert_eq!(copy["oauthAccount"]["accountUuid"], "a");
        assert_eq!(copy["projects"]["/p"]["hasTrustDialogAccepted"], true);
        assert!(copy["projects"].get("/other").is_none());
        assert!(claude_state("{", "/p").is_err());
    }

    #[test]
    fn the_settings_copy_keeps_rules_and_guards_but_no_value_that_signs_in() {
        let text = json!({
            "model": "m", "cleanupPeriodDays": 99,
            "env": {"GITHUB_TOKEN": "s-1", "ANTHROPIC_MODEL": "x", "ANTHROPIC_CUSTOM_HEADERS": "s-2"},
            "permissions": {"deny": ["Read(~/k)", {"odd": "s-3"}], "defaultMode": "plan"},
            "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [
                {"type": "command", "command": "guard", "env": {"T": "s-4"}},
                {"type": "http", "url": "https://example.com", "headers": {"A": "s-5"}}
            ]}]},
            "mcpServers": {"m": "s-6"}, "pluginConfigs": {"p": "s-7"}
        });
        let copy = claude_settings(&text.to_string()).expect("copy");
        assert!(!copy.contains("s-"), "{copy}");
        let copy: Value = serde_json::from_str(&copy).expect("json");
        assert_eq!(copy["cleanupPeriodDays"], 99);
        assert_eq!(copy["env"], json!({"ANTHROPIC_MODEL": "x"}));
        assert_eq!(
            copy["permissions"],
            json!({"deny": ["Read(~/k)"], "defaultMode": "plan"})
        );
        assert_eq!(
            copy["hooks"]["PreToolUse"],
            json!([{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard"}]}])
        );
        for other in [
            json!({"env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:1"}}),
            json!({"env": {"ANTHROPIC_AUTH_TOKEN": "t"}}),
            json!({"apiKeyHelper": "sh"}),
        ] {
            assert!(claude_settings(&other.to_string()).is_err(), "{other}");
        }
    }

    #[test]
    fn a_model_server_or_cloud_account_rules_the_lock_out() {
        let with = |name: &'static str, value: &'static str| {
            variables_rule_out(move |asked| (asked == name).then(|| value.to_owned()))
        };
        assert!(with("ANTHROPIC_BASE_URL", "http://127.0.0.1:1").is_some());
        assert!(with("CLAUDE_CODE_USE_BEDROCK", "1").is_some());
        assert!(with("ANTHROPIC_BASE_URL", "").is_none());
        assert!(with("PATH", "/usr/bin").is_none());
    }

    #[test]
    fn the_sign_in_copy_cannot_renew_itself() {
        let text = r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r","expiresAt":5},
                       "mcpOAuth":{"s":{"accessToken":"b","refreshToken":"q"}}}"#;
        let copy = claude_sign_in(text).expect("copy");
        assert_eq!(copy.expires_at_ms, Some(5));
        let value: Value = serde_json::from_str(&copy.text).expect("json");
        assert_eq!(value["claudeAiOauth"]["accessToken"], "a");
        assert!(value.get("mcpOAuth").is_none(), "another service's sign-in");
        assert!(claude_sign_in(r#"{"mcpOAuth":{}}"#).is_err());
        assert!(!copy.text.to_lowercase().contains("refresh"));
        assert!(claude_sign_in("{").is_err());
    }

    #[test]
    fn claudes_own_sandbox_is_off_whatever_the_profile_says() {
        let argv = words(&[
            "claude",
            "--settings",
            r#"{"sandbox":{"enabled":true},"model":"m"}"#,
        ]);
        let argv = claude_arguments(argv).expect("merged");
        assert_eq!(argv.iter().filter(|a| *a == "--settings").count(), 1);
        let settings: Value = serde_json::from_str(&argv[argv.len() - 1]).expect("json");
        assert_eq!(settings["sandbox"]["enabled"], false);
        assert_eq!(settings["model"], "m");
        assert!(claude_arguments(words(&["claude", "--settings", "/h/s.json"])).is_err());
    }

    #[test]
    fn a_project_is_named_as_claude_names_it() {
        assert_eq!(
            claude_project_name("/home/u/git/.worktrees/a_b").as_deref(),
            Some("-home-u-git--worktrees-a-b")
        );
        assert_eq!(claude_project_name("/é").as_deref(), Some("--"));
        assert_eq!(claude_project_name(&format!("/{}", "a".repeat(200))), None);
    }
}
