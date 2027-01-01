use std::os::unix::fs::PermissionsExt;

use super::*;

const CHECKED: &[&str] = &["git", "rg"];

const ASKED_FILE: &str = "approval-exports-checked";
const CODEX_CLEANED_FILE: &str = "approval-exports-codex-cleaned";

const SHOWN_ENTRIES: usize = 12;

const QUOTING: &[char] = &['\'', '"', '\\', '$', '`'];

const OWN_LANGUAGE: &[&str] = &[
    "awk", "gawk", "sed", "node", "nodejs", "ruby", "perl", "php", "lua", "deno", "bun", "tsx",
    "ts-node", "python", "python3", "mawk", "nawk", "luajit", "pypy", "pypy3", "expect",
];

const READS: &[&str] = &[
    "basename",
    "cat",
    "cksum",
    "cmp",
    "comm",
    "cut",
    "date",
    "df",
    "dirname",
    "du",
    "echo",
    "false",
    "grep",
    "head",
    "hostname",
    "id",
    "jq",
    "ls",
    "md5sum",
    "nl",
    "nproc",
    "od",
    "paste",
    "printf",
    "pwd",
    "readlink",
    "realpath",
    "seq",
    "sha256sum",
    "stat",
    "tac",
    "tail",
    "test",
    "tr",
    "true",
    "uname",
    "wc",
    "which",
    "whoami",
];

const BUILDERS: &[&str] = &["make", "cargo", "npm", "pnpm", "yarn", "go", "just", "task"];

const BUILD_STEPS: &[&str] = &[
    "test", "check", "build", "clippy", "lint", "fmt", "format", "doc", "bench", "vet", "clean",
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
        let quoted = |word: &String| !OWN_LANGUAGE.contains(&first) && word.contains(QUOTING);
        launches(first) && rest.iter().any(|word| names(word) || quoted(word))
    })
}

/// Whether a rule for `argv` is not known to be safe in an agent that checks nothing more.
pub(super) fn argv_needs_check(argv: &[String], prefix: bool) -> bool {
    let Some((first, rest)) = argv.split_first() else {
        return true;
    };
    let switch = |word: &String| {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
        word.starts_with("--") && word.len() > 2 && word.chars().all(plain) && !names(word)
    };
    let step = rest.split_first().is_some_and(|(step, rest)| {
        BUILD_STEPS.contains(&step.as_str()) && rest.iter().all(switch)
    });
    let builds = !prefix && BUILDERS.contains(&first.as_str()) && step;
    !(READS.contains(&first.as_str()) || builds)
}

/// Whether `rule` is not known to be safe in an agent that checks nothing more.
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
    /// Finds which of `entries` the file holds; a missing file holds none.
    fn find(file: PathBuf, entries: &[String]) -> std::io::Result<Self> {
        let entries = match std::fs::read_to_string(&file) {
            Ok(text) => without(&file, &text, entries)?.1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(Self { file, entries })
    }

    /// Takes the entries out of the file a link leads to, and keeps its mode.
    pub(super) fn remove(&self) -> Result<(), String> {
        let write = || {
            let file = std::fs::canonicalize(&self.file)?;
            let mode = std::fs::metadata(&file)?.permissions().mode();
            let text = std::fs::read_to_string(&file)?;
            let kept = without(&self.file, &text, &self.entries)?.0;
            let kept =
                kept.ok_or_else(|| std::io::Error::other("its layout can only be edited by hand"))?;
            agent_kit::fsutil::write_private_atomic_checked(&file, kept.as_bytes(), |tmp| {
                std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(mode))
            })
        };
        write().map_err(|e| {
            let entries = self.entries.join("\n");
            format!("{} ({e})\n{entries}", tilde(&self.file))
        })
    }
}

/// The earlier exports found in every agent file that could be read.
#[derive(Debug)]
pub struct EarlierExports {
    pub files: Vec<EarlierExport>,
    pub all_read: bool,
}

impl EarlierExports {
    /// Asks whether to remove the entries, file by file.
    pub fn question(&self) -> String {
        earlier_exports_question(&self.files)
    }

    /// Removes the entries, remembering it only when all went; returns what is left to do by hand.
    pub fn remove(&self, store: &Path) -> Vec<String> {
        let left: Vec<_> = self.files.iter().filter_map(|f| f.remove().err()).collect();
        if left.is_empty() && self.all_read {
            remember(store, ASKED_FILE);
        }
        left
    }
}

/// Remembers beside the rules file `store` that the user keeps the earlier exports.
pub fn keep_earlier_exports(store: &Path) {
    remember(store, ASKED_FILE);
}

/// Whether nothing is left to clean or ask for the rules file `store`.
pub fn exports_reviewed(store: &Path) -> bool {
    remembered(store, ASKED_FILE) && remembered(store, CODEX_CLEANED_FILE)
}

/// Cleans the app's own Codex file, then returns the earlier exports to ask the user about.
pub fn review_earlier_exports(
    store: &Path,
    codex: Result<CodexTarget, String>,
    home: Option<&Path>,
    sources: &[PathBuf],
) -> Option<EarlierExports> {
    if !remembered(store, CODEX_CLEANED_FILE) {
        match codex.and_then(|target| clean_codex_export(&target)) {
            Ok(_) => remember(store, CODEX_CLEANED_FILE),
            Err(e) => tracing::warn!(error = %e, "earlier Codex rules were not cleaned"),
        }
    }
    if remembered(store, ASKED_FILE) {
        return None;
    }
    let found = AlwaysRules::open(store)
        .ok()?
        .earlier_exports(home, sources);
    if found.files.is_empty() && found.all_read {
        remember(store, ASKED_FILE);
    }
    (!found.files.is_empty()).then_some(found)
}

/// Whether the step `name` was remembered beside the rules file `store`.
fn remembered(store: &Path, name: &str) -> bool {
    store.with_file_name(name).exists()
}

/// Remembers the step `name` beside the rules file `store`.
fn remember(store: &Path, name: &str) {
    if let Err(e) = agent_kit::fsutil::write_private_atomic(&store.with_file_name(name), b"") {
        tracing::warn!(error = %e, name, "a finished review of exports was not remembered");
    }
}

/// Asks whether to remove `found`, file by file.
pub(super) fn earlier_exports_question(found: &[EarlierExport]) -> String {
    let mut out =
        "These entries let other agents run commands without asking that may start another \
                   program, such as git or ripgrep. An earlier version of agent-terminal may have \
                   exported them, or you may have written them yourself."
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

/// Returns `text` without `entries`, if it can be edited, and the ones it held.
fn without(
    file: &Path,
    text: &str,
    entries: &[String],
) -> std::io::Result<(Option<String>, Vec<String>)> {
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
        return Ok((Some(serde_json::to_string_pretty(&settings)?), held));
    }
    let mut table: toml::Table = text.parse().map_err(std::io::Error::other)?;
    let allow = table.get_mut("allow").and_then(toml::Value::as_table_mut);
    for (array, value) in allow.into_iter().flatten() {
        let Some(values) = value.as_array_mut() else {
            continue;
        };
        values.retain(|value| {
            let entry = value
                .as_str()
                .map(|v| format!("{array} = {}", toml_string(v)));
            let ours = entry.filter(|e| entries.contains(e));
            let keep = ours.is_none();
            held.extend(ours);
            keep
        });
    }
    let kept = without_lines(text, entries);
    let whole = kept.parse::<toml::Table>().is_ok_and(|k| k == table);
    Ok((whole.then_some(kept), held))
}

/// Returns `text` without the lines of an `[allow]` array that hold one of `entries` alone.
fn without_lines(text: &str, entries: &[String]) -> String {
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
        if !in_allow || !entries.contains(&entry) {
            kept.push_str(line);
        }
    }
    kept
}

/// Rewrites the app's own Codex file without the rules that need the app's check.
pub(super) fn clean_codex_export(target: &CodexTarget) -> Result<usize, String> {
    let file = target.export_file();
    match std::fs::symlink_metadata(&file) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{} cannot be read: {e}", tilde(&file))),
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
    /// The global rules an export leaves out because they may start another program.
    pub(super) fn withheld(&self) -> impl Iterator<Item = &Rule> {
        self.rules
            .iter()
            .filter(|r| r.workspace == "*" && needs_check(r))
    }

    /// Finds the entries in the user's agent files that match a rule no export writes any more.
    pub(super) fn earlier_exports(
        &self,
        home: Option<&Path>,
        sources: &[PathBuf],
    ) -> EarlierExports {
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
        let mut found = EarlierExports {
            files: Vec::new(),
            all_read: true,
        };
        for (file, entries) in files {
            match EarlierExport::find(file, &entries) {
                Ok(export) if export.entries.is_empty() => {}
                Ok(export) => found.files.push(export),
                Err(e) => {
                    tracing::warn!(error = %e, "an agent's approvals could not be read");
                    found.all_read = false;
                }
            }
        }
        found
    }
}
