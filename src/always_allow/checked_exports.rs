use super::*;

const CHECKED: &[&str] = &["git", "rg"];

const LAUNCHERS: &[&str] = &[
    "env", "sudo", "doas", "su", "npx", "builtin", "command", "eval", "exec", "xargs", "parallel",
    "watch", "timeout", "nice", "nohup", "flock", "ionice", "chrt", "taskset", "setsid", "stdbuf",
    "strace", "ltrace", "gdb", "valgrind", "busybox", "time",
];

const DONE_FILE: &str = "approval-exports-checked";

/// Whether `word` is `program`, or a command line that has it as a word.
pub(super) fn names(word: &str, program: &str) -> bool {
    word.split(|c: char| c.is_whitespace() || "'\"=".contains(c) || SHELL_SYNTAX.contains(&c))
        .any(|part| basename(part) == program)
}

/// Whether a rule for `argv` holds only while the app checks each command's settings.
pub(super) fn argv_needs_check(argv: &[String], prefix: bool) -> bool {
    let Some((first, rest)) = argv.split_first() else {
        return false;
    };
    let first = basename(first);
    let starts_any = LAUNCHERS.contains(&first) || SHELLS.contains(&first);
    CHECKED.contains(&first)
        || (prefix && starts_any)
        || ((starts_any || WRAPPERS.contains(&first))
            && rest
                .iter()
                .any(|word| CHECKED.iter().any(|program| names(word, program))))
}

/// Whether `rule` holds only while the app checks each command's settings.
pub(super) fn needs_check(rule: &Rule) -> bool {
    matches!(&rule.target, Target::Argv { argv, prefix } if argv_needs_check(argv, *prefix))
}

/// The `permissions.toml` array and entry of `rule`.
pub(super) fn toml_entry(rule: &Rule) -> Option<(&'static str, String)> {
    match &rule.target {
        Target::Argv { argv, prefix } => Some((
            if *prefix { "shell" } else { "shell_exact" },
            argv_text(argv),
        )),
        Target::Mcp { server, tool } => Some(("mcp", format!("{server}/{tool}"))),
        Target::Path { .. } | Target::Dir { .. } | Target::LocalMcp { .. } => None,
    }
}

/// The Claude settings entry of `rule`.
pub(super) fn claude_entry(rule: &Rule) -> Option<String> {
    match &rule.target {
        Target::Argv { argv, prefix } if *prefix => Some(format!("Bash({}:*)", argv_text(argv))),
        Target::Argv { argv, .. } => Some(format!("Bash({})", argv_text(argv))),
        Target::Mcp { server, tool } => Some(format!("mcp__{server}__{tool}")),
        Target::Path { .. } | Target::Dir { .. } | Target::LocalMcp { .. } => None,
    }
}

/// The Antigravity settings entry of `rule`.
pub(super) fn agy_entry(rule: &Rule) -> Option<String> {
    match &rule.target {
        Target::Argv { argv, prefix: true } => Some(format!("command({})", argv_text(argv))),
        Target::Mcp { server, tool } => Some(format!("mcp({server}/{tool})")),
        Target::Argv { .. }
        | Target::Path { .. }
        | Target::Dir { .. }
        | Target::LocalMcp { .. } => None,
    }
}

/// What removing earlier exports did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Retracted {
    pub removed: usize,
    pub failed: Vec<String>,
}

impl Retracted {
    /// What the user is told, if anything was removed.
    pub fn summary(&self) -> Option<String> {
        (self.removed > 0).then(|| {
            format!(
                "Removed {} earlier git or ripgrep approval{} from other agents' settings; those \
                 agents ask again",
                self.removed,
                plural(self.removed)
            )
        })
    }

    fn note(&mut self, file: &Path, result: Result<Vec<String>, String>) {
        match result {
            Ok(entries) => {
                for entry in &entries {
                    tracing::info!(file = %file.display(), entry, "removed an earlier export");
                }
                self.removed += entries.len();
            }
            Err(e) => {
                tracing::warn!(file = %file.display(), error = %e, "earlier exports not removed");
                self.failed.push(format!("{} ({e})", tilde(file)));
            }
        }
    }
}

/// Whether earlier exports of the rules file at `path` were already removed.
pub fn exports_checked(path: &Path) -> bool {
    path.with_file_name(DONE_FILE).exists()
}

/// Reads `path`, or `None` when there is no such file.
fn read_present(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    agent_kit::fsutil::write_private_atomic(path, text.as_bytes()).map_err(|e| e.to_string())
}

/// Removes `entries` from the allow list of the JSON settings at `path`.
fn remove_json(path: &Path, entries: &[String]) -> Result<Vec<String>, String> {
    let Some(text) = read_present(path)? else {
        return Ok(Vec::new());
    };
    let mut settings: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut removed = Vec::new();
    if let Some(allow) = settings
        .pointer_mut("/permissions/allow")
        .and_then(Value::as_array_mut)
    {
        allow.retain(|value| {
            let ours = value
                .as_str()
                .filter(|s| entries.iter().any(|entry| entry == s));
            removed.extend(ours.map(str::to_owned));
            ours.is_none()
        });
    }
    if !removed.is_empty() {
        let text = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
        write(path, &text)?;
    }
    Ok(removed)
}

/// Removes the lines an export wrote for `entries` from the `permissions.toml` at `path`.
fn remove_toml(path: &Path, entries: &[(&'static str, String)]) -> Result<Vec<String>, String> {
    let Some(text) = read_present(path)? else {
        return Ok(Vec::new());
    };
    let mut removed = Vec::new();
    let mut kept = String::with_capacity(text.len());
    let (mut in_allow, mut array) = (false, String::new());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_allow = trimmed == "[allow]";
            array.clear();
        } else if let Some((key, _)) = trimmed.split_once('=') {
            if !key.starts_with(['"', '#']) {
                key.trim().clone_into(&mut array);
            }
        }
        let ours = entries.iter().find(|(name, entry)| {
            in_allow && array == *name && line.trim_end() == format!("    {},", toml_string(entry))
        });
        match ours {
            Some((_, entry)) => removed.push(entry.clone()),
            None => kept.push_str(line),
        }
    }
    if !removed.is_empty() {
        write(path, &kept)?;
    }
    Ok(removed)
}

/// Rewrites the app's own Codex file without the rules that need the app's check.
fn remove_codex(target: &CodexTarget) -> Result<Vec<String>, String> {
    let file = target.export_file();
    if std::fs::symlink_metadata(&file).is_err() {
        return Ok(Vec::new());
    }
    let parsed = codex_rules::parse(&read_bounded(&file, CODEX_FILE_CAP, false)?);
    let foreign = parsed
        .rules
        .iter()
        .any(|r| r.decision != codex_rules::Decision::Allow);
    if parsed.broken || parsed.unreadable > 0 || parsed.other > 0 || foreign {
        return Err("it was edited; the next export replaces it".to_owned());
    }
    let (removed, kept): (Vec<_>, Vec<_>) = parsed
        .rules
        .into_iter()
        .flat_map(|r| r.patterns)
        .partition(|pattern| argv_needs_check(pattern, true));
    if removed.is_empty() {
        return Ok(Vec::new());
    }
    let hosts: Vec<_> = parsed
        .hosts
        .into_iter()
        .filter(|host| kept.iter().any(|rule| rule.first() == Some(&host.name)))
        .collect();
    let text = codex_rules::render(&kept, &hosts).ok_or("it could not be rewritten")?;
    write_codex_rules(target, &text, &|tmp| {
        codex_check(target, &[tmp.to_path_buf()])
    })?;
    Ok(removed.iter().map(|rule| argv_text(rule)).collect())
}

impl AlwaysRules {
    /// The global rules an export leaves out because only the app checks their commands.
    pub(super) fn withheld(&self) -> impl Iterator<Item = &Rule> {
        self.rules
            .iter()
            .filter(|r| r.workspace == "*" && needs_check(r))
    }

    /// Removes, once, what earlier versions exported for rules that need the app's check.
    pub fn retract_exports(
        path: &Path,
        home: Option<&Path>,
        sources: &[PathBuf],
        codex: Result<&CodexTarget, &str>,
    ) -> Result<Retracted, StoreError> {
        with_store_lock(path, || {
            let mut out = Retracted::default();
            if exports_checked(path) {
                return Ok(out);
            }
            let rules = Self::open(path)?;
            let typed_in: Vec<_> = rules
                .withheld()
                .filter(|r| r.origin != "import")
                .filter_map(toml_entry)
                .collect();
            for source in sources {
                out.note(source, remove_toml(source, &typed_in));
            }
            if let Some(home) = home_dir(home) {
                let entries: Vec<_> = rules.withheld().filter_map(claude_entry).collect();
                let file = claude_settings(&home);
                out.note(&file, remove_json(&file, &entries));
                let entries: Vec<_> = rules.withheld().filter_map(agy_entry).collect();
                let file = agy_settings(&home);
                out.note(&file, remove_json(&file, &entries));
            }
            match codex {
                Ok(target) => out.note(&target.export_file(), remove_codex(target)),
                Err(e) => out.failed.push(format!("Codex ({e})")),
            }
            if out.failed.is_empty() {
                write(&path.with_file_name(DONE_FILE), "").map_err(StoreError::Write)?;
            }
            Ok(out)
        })
    }
}
