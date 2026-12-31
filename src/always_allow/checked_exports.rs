use std::os::unix::fs::PermissionsExt;

use super::*;

const CHECKED: &[&str] = &["git", "rg"];

const ASKED_FILE: &str = "approval-exports-checked";

const SHOWN_ENTRIES: usize = 12;

const QUOTING: &[char] = &['\'', '"', '\\', '$', '`'];

const OWN_LANGUAGE: &[&str] = &[
    "awk", "gawk", "sed", "node", "nodejs", "ruby", "perl", "php", "lua", "deno", "bun", "tsx",
    "ts-node",
];

/// Whether `word` holds git or ripgrep as a word.
fn names(word: &str) -> bool {
    word.split(|c: char| {
        c.is_whitespace() || "=,".contains(c) || QUOTING.contains(&c) || SHELL_SYNTAX.contains(&c)
    })
    .any(|part| {
        CHECKED.contains(&basename(part))
            || (part.starts_with('-') && CHECKED.iter().any(|p| part.ends_with(p)))
    })
}

/// Whether the launcher that starts `argv` may start git or ripgrep.
pub(super) fn may_launch(argv: &[String]) -> bool {
    argv.split_first().is_some_and(|(first, rest)| {
        let first = basename(first);
        let launches = WRAPPERS.contains(&first) || SHELLS.contains(&first);
        let quoted = |word: &String| !OWN_LANGUAGE.contains(&first) && word.contains(QUOTING);
        launches && rest.iter().any(|word| names(word) || quoted(word))
    })
}

/// Whether a rule for `argv` holds only while the app checks each command's settings.
pub(super) fn argv_needs_check(argv: &[String], prefix: bool) -> bool {
    let Some((first, rest)) = argv.split_first() else {
        return false;
    };
    let first = basename(first);
    CHECKED.contains(&first)
        || ((WRAPPERS.contains(&first) || SHELLS.contains(&first))
            && (prefix
                || rest
                    .iter()
                    .any(|word| names(word) || word.contains(QUOTING))))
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

/// Entries of one agent file that an earlier version may have exported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierExport {
    pub file: PathBuf,
    pub entries: Vec<String>,
}

impl EarlierExport {
    /// Finds which of `entries` the file holds.
    fn find(file: PathBuf, entries: &[String]) -> Option<Self> {
        let text = std::fs::read_to_string(&file).ok()?;
        let entries = without(&file, &text, entries).ok()?.1;
        (!entries.is_empty()).then_some(Self { file, entries })
    }

    /// Takes the entries out of the file a link leads to, and keeps its mode.
    pub fn remove(&self) -> Result<(), String> {
        let write = || {
            let file = std::fs::canonicalize(&self.file)?;
            let mode = std::fs::metadata(&file)?.permissions().mode();
            let text = std::fs::read_to_string(&file)?;
            let (kept, _) = without(&self.file, &text, &self.entries)?;
            agent_kit::fsutil::write_private_atomic_checked(&file, kept.as_bytes(), |tmp| {
                std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(mode))
            })
        };
        write().map_err(|e| format!("{} ({e})", tilde(&self.file)))
    }
}

/// Asks whether to remove `found`, file by file.
pub fn earlier_exports_question(found: &[EarlierExport]) -> String {
    let mut out = "These entries let other agents start git or ripgrep without asking. An earlier \
                   version of agent-terminal may have exported them, or you may have written them \
                   yourself."
        .to_owned();
    for export in found {
        out.push_str(&format!("\n\n{}", tilde(&export.file)));
        for entry in export.entries.iter().take(SHOWN_ENTRIES) {
            out.push_str(&format!("\n{entry}"));
        }
        if let Some(more) = export.entries.len().checked_sub(SHOWN_ENTRIES + 1) {
            out.push_str(&format!("\nand {} more", more + 1));
        }
    }
    out
}

/// Whether the user was already asked about earlier exports of the rules file at `path`.
pub fn exports_asked(path: &Path) -> bool {
    path.with_file_name(ASKED_FILE).exists()
}

/// Remembers that the user was asked about earlier exports.
pub fn set_exports_asked(path: &Path) -> std::io::Result<()> {
    agent_kit::fsutil::write_private_atomic(&path.with_file_name(ASKED_FILE), b"")
}

/// Returns `text` without `entries`, and the ones it held.
fn without(file: &Path, text: &str, entries: &[String]) -> std::io::Result<(String, Vec<String>)> {
    let mut held = Vec::new();
    if file.extension().is_some_and(|e| e == "json") {
        let mut settings: Value = serde_json::from_str(text)?;
        if let Some(Value::Array(allow)) = settings.pointer_mut("/permissions/allow") {
            allow.retain(|value| {
                let ours = value.as_str().filter(|s| entries.iter().any(|e| e == s));
                held.extend(ours.map(str::to_owned));
                ours.is_none()
            });
        }
        return Ok((serde_json::to_string_pretty(&settings)?, held));
    }
    let mut kept = String::with_capacity(text.len());
    let (mut in_allow, mut array) = (false, "");
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_allow = trimmed == "[allow]";
        } else if let Some((key, _)) = trimmed.split_once('=') {
            if !key.starts_with(['"', '#']) {
                array = key.trim();
            }
        }
        let entry = format!("{array} = {}", trimmed.trim_end_matches(','));
        if in_allow && entries.contains(&entry) {
            held.push(entry);
        } else {
            kept.push_str(line);
        }
    }
    Ok((kept, held))
}

/// Rewrites the app's own Codex file without the rules that need the app's check.
pub fn clean_codex_export(target: &CodexTarget) -> Result<usize, String> {
    let file = target.export_file();
    if std::fs::symlink_metadata(&file).is_err() {
        return Ok(0);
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
        return Ok(0);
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
    Ok(removed.len())
}

impl AlwaysRules {
    /// The global rules an export leaves out because only the app checks their commands.
    pub(super) fn withheld(&self) -> impl Iterator<Item = &Rule> {
        self.rules
            .iter()
            .filter(|r| r.workspace == "*" && needs_check(r))
    }

    /// Finds the entries in the user's agent files that match a rule no export writes any more.
    pub fn earlier_exports(&self, home: Option<&Path>, sources: &[PathBuf]) -> Vec<EarlierExport> {
        let toml: Vec<_> = self
            .withheld()
            .filter_map(toml_entry)
            .map(|(array, entry)| format!("{array} = {}", toml_string(&entry)))
            .collect();
        let mut files: Vec<_> = sources.iter().map(|s| (s.clone(), toml.clone())).collect();
        if let Some(home) = home_dir(home) {
            let claude = self.withheld().filter_map(claude_entry).collect();
            files.push((claude_settings(&home), claude));
            let agy = self.withheld().filter_map(agy_entry).collect();
            files.push((agy_settings(&home), agy));
        }
        files
            .into_iter()
            .filter_map(|(file, entries)| EarlierExport::find(file, &entries))
            .collect()
    }
}
