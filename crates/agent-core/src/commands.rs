use std::ops::Range;

use crate::adapter::Driver;
use crate::caps::{Capabilities, Feature};
use crate::event::{AgentCommand, AgentCommandKind};

/// What the user is completing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Slash,
    File,
    Skill,
}

/// An active completion trigger under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub kind: TriggerKind,
    pub query: String,
    pub range: Range<usize>,
    pub at_prompt_start: bool,
}

/// Finds the trigger the cursor sits in, if any.
pub fn detect_trigger(text: &str, cursor: usize) -> Option<Trigger> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let before = &text[..cursor];
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let token = &before[start..];
    let sigil = token.chars().next()?;
    let kind = match sigil {
        '/' => TriggerKind::Slash,
        '@' => TriggerKind::File,
        '$' => TriggerKind::Skill,
        _ => return None,
    };
    let at_prompt_start = text[..start].trim().is_empty();
    if kind == TriggerKind::Slash && !at_prompt_start {
        return None;
    }
    Some(Trigger {
        kind,
        query: token[sigil.len_utf8()..].to_owned(),
        range: start..cursor,
        at_prompt_start,
    })
}

/// What the UI does when a built-in is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinAction {
    OpenModelPicker,
    OpenMcpPanel,
    OpenSettings,
    Compact,
    Handoff,
    Fork,
    CompareForks,
    OpenImages,
    AskSeveral,
    Schedule,
    SetMode,
    OpenUsage,
    OpenContext,
    Rewind,
    NewThread,
    Help,
}

/// A command the app handles itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Builtin {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub description: &'static str,
    pub hint: Option<&'static str>,
    pub action: BuiltinAction,
}

impl Builtin {
    /// Returns whether `name` is this command's name or an alias.
    fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
    }

    /// Returns whether the agent behind `caps` can back this command.
    pub fn available(&self, caps: &Capabilities) -> bool {
        self.feature().is_none_or(|f| caps.supports(f))
    }

    /// Returns the capability this command needs, if any.
    pub fn feature(&self) -> Option<Feature> {
        match self.action {
            BuiltinAction::OpenModelPicker => Some(Feature::ModelList),
            BuiltinAction::OpenMcpPanel => Some(Feature::McpPanel),
            BuiltinAction::OpenSettings => Some(Feature::SettingsPanel),
            BuiltinAction::OpenUsage => Some(Feature::Usage),
            BuiltinAction::OpenContext => Some(Feature::ContextUsage),
            BuiltinAction::Compact
            | BuiltinAction::Handoff
            | BuiltinAction::Fork
            | BuiltinAction::CompareForks
            | BuiltinAction::OpenImages
            | BuiltinAction::AskSeveral
            | BuiltinAction::Schedule
            | BuiltinAction::SetMode
            | BuiltinAction::Rewind
            | BuiltinAction::NewThread
            | BuiltinAction::Help => None,
        }
    }
}

static BUILTINS: [Builtin; 16] = [
    Builtin {
        name: "model",
        aliases: &[],
        description: "Choose the model and effort",
        hint: None,
        action: BuiltinAction::OpenModelPicker,
    },
    Builtin {
        name: "mcp",
        aliases: &[],
        description: "Manage MCP servers",
        hint: None,
        action: BuiltinAction::OpenMcpPanel,
    },
    Builtin {
        name: "config",
        aliases: &[],
        description: "View and edit settings",
        hint: None,
        action: BuiltinAction::OpenSettings,
    },
    Builtin {
        name: "compact",
        aliases: &["compress"],
        description: "Compact the conversation context",
        hint: None,
        action: BuiltinAction::Compact,
    },
    Builtin {
        name: "handoff",
        aliases: &[],
        description: "Continue this thread in another agent",
        hint: Some("<agent>"),
        action: BuiltinAction::Handoff,
    },
    Builtin {
        name: "fork",
        aliases: &[],
        description: "Branch the thread from this turn (/fork worktree: in its own worktree)",
        hint: None,
        action: BuiltinAction::Fork,
    },
    Builtin {
        name: "compare",
        aliases: &[],
        description: "Compare this thread with a fork, side by side",
        hint: None,
        action: BuiltinAction::CompareForks,
    },
    Builtin {
        name: "images",
        aliases: &[],
        description: "Show every image in this thread and its sub-agents",
        hint: None,
        action: BuiltinAction::OpenImages,
    },
    Builtin {
        name: "ask",
        aliases: &[],
        description: "Ask several agents the same prompt side by side",
        hint: Some("[prompt]"),
        action: BuiltinAction::AskSeveral,
    },
    Builtin {
        name: "schedule",
        aliases: &[],
        description: "Schedule a prompt to run once or on a repeat timer",
        hint: Some("[prompt]"),
        action: BuiltinAction::Schedule,
    },
    Builtin {
        name: "mode",
        aliases: &[],
        description: "Set the interaction mode",
        hint: Some("plan|default|accept-edits"),
        action: BuiltinAction::SetMode,
    },
    Builtin {
        name: "usage",
        aliases: &[],
        description: "Show quota and usage",
        hint: None,
        action: BuiltinAction::OpenUsage,
    },
    Builtin {
        name: "context",
        aliases: &[],
        description: "Show the context window gauge",
        hint: None,
        action: BuiltinAction::OpenContext,
    },
    Builtin {
        name: "rewind",
        aliases: &[],
        description: "Undo the last turn's file changes",
        hint: None,
        action: BuiltinAction::Rewind,
    },
    Builtin {
        name: "clear",
        aliases: &["new"],
        description: "Start a new thread",
        hint: None,
        action: BuiltinAction::NewThread,
    },
    Builtin {
        name: "help",
        aliases: &[],
        description: "List commands and shortcuts",
        hint: None,
        action: BuiltinAction::Help,
    },
];

/// The built-in command registry.
pub fn builtins() -> &'static [Builtin] {
    &BUILTINS
}

/// Where `/fork` puts the fork, from what follows the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkPlace {
    Here,
    Worktree,
}

/// Reads the option of `/fork` as where the fork goes.
pub fn fork_place(args: &str) -> Option<ForkPlace> {
    match args.trim().to_lowercase().as_str() {
        "" => Some(ForkPlace::Here),
        "worktree" => Some(ForkPlace::Worktree),
        _ => None,
    }
}

/// Normalizes a typed command name: no leading slashes, lowercase.
fn normalize_name(name: &str) -> String {
    name.trim().trim_start_matches('/').to_lowercase()
}

/// Resolves a typed name or alias to a built-in the agent can back.
pub fn resolve_alias(name: &str, caps: &Capabilities) -> Option<&'static Builtin> {
    let name = normalize_name(name);
    BUILTINS
        .iter()
        .find(|b| b.answers_to(&name))
        .filter(|b| b.available(caps))
}

/// Finds a built-in the agent cannot back, with its missing feature.
pub fn unavailable_builtin(name: &str, caps: &Capabilities) -> Option<(&'static Builtin, Feature)> {
    let name = normalize_name(name);
    let builtin = BUILTINS.iter().find(|b| b.answers_to(&name))?;
    let feature = builtin.feature().filter(|f| !caps.supports(*f))?;
    Some((builtin, feature))
}

/// Returns the text that asks the agent to compact with `args`, if it has such a command.
pub fn compact_text(caps: &Capabilities, args: &str) -> Option<String> {
    let cmd = caps
        .compact_command
        .as_deref()?
        .trim()
        .trim_start_matches('/');
    if cmd.is_empty() {
        return None;
    }
    Some(match args.trim() {
        "" => format!("/{cmd}"),
        args => format!("/{cmd} {args}"),
    })
}

/// Returns what follows `/compact` when `text` is that command.
pub fn compact_arguments(text: &str) -> Option<&str> {
    let text = text.trim();
    let word = text.split_whitespace().next()?;
    word.eq_ignore_ascii_case("/compact")
        .then(|| text[word.len()..].trim())
}

/// Returns the command name a message starts with, without its slash; a path is none.
pub fn slash_name(text: &str) -> Option<&str> {
    let name = text.split_whitespace().next()?.strip_prefix('/')?;
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':');
    (!name.is_empty() && name.chars().all(valid)).then_some(name)
}

/// Returns whether an agent reads slash commands out of its prompts itself.
fn parses_commands(driver: Driver) -> bool {
    match driver {
        Driver::Claude | Driver::Agy => true,
        Driver::Codex | Driver::Local => false,
    }
}

/// Returns the command name in `text` that neither the app nor the agent has.
pub fn unknown_command<'a>(
    text: &'a str,
    driver: Driver,
    reported: &[AgentCommand],
) -> Option<&'a str> {
    let name = slash_name(text)?;
    if parses_commands(driver) {
        return None;
    }
    let wanted = normalize_name(name);
    let known = BUILTINS.iter().any(|b| b.answers_to(&wanted))
        || reported.iter().any(|c| normalize_name(&c.name) == wanted);
    (!known).then_some(name)
}

/// Returns the command name in `text` that would reach this agent as words, not as a command.
pub fn missing_command<'a>(
    text: &'a str,
    driver: Driver,
    caps: &Capabilities,
    reported: &[AgentCommand],
) -> Option<&'a str> {
    let name = slash_name(text)?;
    let wanted = normalize_name(name);
    if reported.iter().any(|c| normalize_name(&c.name) == wanted) {
        return None;
    }
    let takes = match compact_arguments(text) {
        Some(args) => compact_text(caps, args).is_some(),
        None => parses_commands(driver) && unavailable_builtin(name, caps).is_none(),
    };
    (!takes).then_some(name)
}

/// Where a completion comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CompletionKind {
    Builtin,
    Agent,
    Skill,
    Saved,
}

impl CompletionKind {
    pub const ALL: [CompletionKind; 4] = [
        CompletionKind::Builtin,
        CompletionKind::Agent,
        CompletionKind::Skill,
        CompletionKind::Saved,
    ];

    /// The typeahead row's badge word and the sigil its name is shown with.
    pub fn badge(self) -> (&'static str, char) {
        match self {
            CompletionKind::Builtin => ("app", '/'),
            CompletionKind::Agent => ("agent", '/'),
            CompletionKind::Skill => ("skill", '$'),
            CompletionKind::Saved => ("prompt", '/'),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub kind: CompletionKind,
    pub name: String,
    pub description: String,
    pub hint: Option<String>,
    pub insert_text: String,
}

/// Builds the ranked completion candidates for a trigger.
pub fn completion_items(
    builtins: &[Builtin],
    agent: &[AgentCommand],
    driver_caps: &Capabilities,
    trigger: &Trigger,
) -> Vec<CompletionItem> {
    completion_items_with(builtins, agent, &[], driver_caps, trigger)
}

/// Builds the ranked completion candidates for a trigger, with saved prompts.
pub fn completion_items_with(
    builtins: &[Builtin],
    agent: &[AgentCommand],
    saved: &[CompletionItem],
    driver_caps: &Capabilities,
    trigger: &Trigger,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    match trigger.kind {
        TriggerKind::File => return items,
        TriggerKind::Slash => {
            let shown: Vec<&Builtin> = builtins
                .iter()
                .filter(|b| b.available(driver_caps))
                .collect();
            items.extend(shown.iter().map(|b| builtin_item(b)));
            if trigger.at_prompt_start {
                for cmd in agent {
                    let name = normalize_name(&cmd.name);
                    if cmd.kind != AgentCommandKind::Command
                        || name.is_empty()
                        || builtins.iter().any(|b| b.answers_to(&name))
                        || items
                            .iter()
                            .any(|i| i.kind == CompletionKind::Agent && i.name == name)
                    {
                        continue;
                    }
                    items.push(agent_item(CompletionKind::Agent, name, cmd, '/'));
                }
                for item in saved {
                    let name = normalize_name(&item.name);
                    if item.kind != CompletionKind::Saved
                        || name.is_empty()
                        || builtins.iter().any(|b| b.answers_to(&name))
                        || items
                            .iter()
                            .any(|i| i.kind == CompletionKind::Saved && i.name == name)
                    {
                        continue;
                    }
                    items.push(CompletionItem {
                        insert_text: format!("/{name} "),
                        name,
                        ..item.clone()
                    });
                }
            }
        }
        TriggerKind::Skill => {
            for cmd in agent.iter().filter(|c| c.kind == AgentCommandKind::Skill) {
                let name = cmd.name.trim().trim_start_matches('$').to_owned();
                if name.is_empty()
                    || items
                        .iter()
                        .any(|i: &CompletionItem| i.name.eq_ignore_ascii_case(&name))
                {
                    continue;
                }
                items.push(agent_item(CompletionKind::Skill, name, cmd, '$'));
            }
        }
    }
    rank(items, &trigger.query, builtins)
}

fn builtin_item(b: &Builtin) -> CompletionItem {
    CompletionItem {
        kind: CompletionKind::Builtin,
        name: b.name.to_owned(),
        description: b.description.to_owned(),
        hint: b.hint.map(str::to_owned),
        insert_text: format!("/{} ", b.name),
    }
}

fn agent_item(
    kind: CompletionKind,
    name: String,
    cmd: &AgentCommand,
    sigil: char,
) -> CompletionItem {
    CompletionItem {
        kind,
        description: cmd.description.clone().unwrap_or_default(),
        hint: cmd.argument_hint.clone().filter(|h| !h.is_empty()),
        insert_text: format!("{sigil}{name} "),
        name,
    }
}

const NAME_MARKERS: &[char] = &['-', '_', '/'];
const DESCRIPTION_MARKERS: &[char] = &[' ', '-', '_', '/'];

struct Bases {
    exact: u32,
    prefix: Option<u32>,
    boundary: Option<u32>,
    includes: Option<u32>,
    fuzzy: Option<u32>,
}

const NAME_BASES: Bases = Bases {
    exact: 0,
    prefix: Some(2),
    boundary: Some(4),
    includes: Some(6),
    fuzzy: Some(100),
};

const DESCRIPTION_BASES: Bases = Bases {
    exact: 20,
    prefix: Some(22),
    boundary: Some(24),
    includes: Some(26),
    fuzzy: None,
};

fn length_penalty(value_len: usize, query_len: usize) -> u32 {
    u32::try_from(value_len.saturating_sub(query_len).min(64)).unwrap_or(64)
}

/// Returns the character index of `needle` in `haystack`, if present.
fn char_find(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .find(needle)
        .map(|byte| haystack[..byte].chars().count())
}

/// Lower is better. Both inputs must already be lowercase.
fn score_subsequence(value: &str, query: &str) -> Option<u32> {
    let value: Vec<char> = value.chars().collect();
    let query: Vec<char> = query.chars().collect();
    if query.is_empty() {
        return Some(0);
    }
    let (mut qi, mut first, mut prev) = (0usize, None::<usize>, None::<usize>);
    let mut gap = 0usize;
    for (vi, c) in value.iter().enumerate() {
        if *c != query[qi] {
            continue;
        }
        let first_idx = *first.get_or_insert(vi);
        if let Some(p) = prev {
            gap += vi - p - 1;
        }
        prev = Some(vi);
        qi += 1;
        if qi == query.len() {
            let span = vi - first_idx + 1 - query.len();
            let len_pen = value.len().saturating_sub(query.len()).min(64);
            let total = first_idx * 2 + gap * 3 + span + len_pen;
            return Some(u32::try_from(total).unwrap_or(u32::MAX));
        }
    }
    None
}

/// Returns a tiered match score for a query, if it matches.
fn score_query_match(value: &str, query: &str, bases: &Bases, markers: &[char]) -> Option<u32> {
    if value.is_empty() || query.is_empty() {
        return None;
    }
    if value == query {
        return Some(bases.exact);
    }
    let (vlen, qlen) = (value.chars().count(), query.chars().count());
    let penalty = length_penalty(vlen, qlen);
    if value.starts_with(query) {
        if let Some(base) = bases.prefix {
            return Some(base + penalty);
        }
    }
    if let Some(base) = bases.boundary {
        let best = markers
            .iter()
            .filter_map(|m| char_find(value, &format!("{m}{query}")).map(|i| i + 1))
            .min();
        if let Some(index) = best {
            return Some(base + u32::try_from(index * 2).unwrap_or(u32::MAX) + penalty);
        }
    }
    if let (Some(base), Some(index)) = (bases.includes, char_find(value, query)) {
        return Some(base + u32::try_from(index * 2).unwrap_or(u32::MAX) + penalty);
    }
    if let Some(base) = bases.fuzzy {
        return score_subsequence(value, query).map(|s| base + s);
    }
    None
}

fn score_item(item: &CompletionItem, query: &str, builtins: &[Builtin]) -> Option<u32> {
    let name = item.name.to_lowercase();
    let mut best = score_query_match(&name, query, &NAME_BASES, NAME_MARKERS);
    let builtin = builtins.iter().find(|b| b.name == item.name);
    if let (CompletionKind::Builtin, Some(b)) = (item.kind, builtin) {
        for alias in b.aliases {
            best = best.min_or(score_query_match(alias, query, &NAME_BASES, NAME_MARKERS));
        }
    }
    best.min_or(score_query_match(
        &item.description.to_lowercase(),
        query,
        &DESCRIPTION_BASES,
        DESCRIPTION_MARKERS,
    ))
}

/// A minimum over optional scores, where `None` is no match.
trait MinOr {
    fn min_or(self, other: Self) -> Self;
}

impl MinOr for Option<u32> {
    fn min_or(self, other: Self) -> Self {
        match (self, other) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, None) => a,
            (None, b) => b,
        }
    }
}

/// Ranks `items` against `query`.
fn rank(items: Vec<CompletionItem>, query: &str, builtins: &[Builtin]) -> Vec<CompletionItem> {
    let query = query.trim().trim_start_matches('/').to_lowercase();
    if query.is_empty() {
        return items;
    }
    let mut scored: Vec<(u32, CompletionItem)> = items
        .into_iter()
        .filter_map(|item| score_item(&item, &query, builtins).map(|s| (s, item)))
        .collect();
    scored.sort_by(|(sa, a), (sb, b)| {
        sa.cmp(sb)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.name.cmp(&b.name))
    });
    scored.into_iter().map(|(_, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(name: &str, kind: AgentCommandKind) -> AgentCommand {
        AgentCommand {
            name: name.to_owned(),
            description: None,
            argument_hint: None,
            kind,
        }
    }

    fn slash(query: &str) -> Trigger {
        Trigger {
            kind: TriggerKind::Slash,
            query: query.to_owned(),
            range: 0..query.len() + 1,
            at_prompt_start: true,
        }
    }

    fn names(items: &[CompletionItem]) -> Vec<&str> {
        items.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn slash_at_prompt_start() {
        let t = detect_trigger("/mo", 3).expect("trigger");
        assert_eq!(t.kind, TriggerKind::Slash);
        assert_eq!(t.query, "mo");
        assert_eq!(t.range, 0..3);
        assert!(t.at_prompt_start);
    }

    #[test]
    fn slash_after_leading_whitespace_is_prompt_start() {
        let t = detect_trigger("  \n/mo", 6).expect("trigger");
        assert!(t.at_prompt_start);
        assert_eq!(t.range, 3..6);
    }

    #[test]
    fn slash_mid_prompt_is_not_a_trigger() {
        assert!(detect_trigger("hello /mo", 9).is_none());
        assert!(detect_trigger("path/to", 7).is_none());
    }

    #[test]
    fn at_and_dollar_trigger_anywhere_at_a_word_boundary() {
        let f = detect_trigger("see @src/ma", 11).expect("file");
        assert_eq!(f.kind, TriggerKind::File);
        assert_eq!(f.query, "src/ma");
        assert_eq!(f.range, 4..11);
        assert!(!f.at_prompt_start);
        let s = detect_trigger("use $rev", 8).expect("skill");
        assert_eq!(s.kind, TriggerKind::Skill);
        assert_eq!(s.query, "rev");
    }

    #[test]
    fn sigils_inside_a_word_do_not_trigger() {
        assert!(detect_trigger("mail a@b", 8).is_none());
        assert!(detect_trigger("cost US$5", 9).is_none());
    }

    #[test]
    fn cursor_uses_text_before_it_only() {
        let t = detect_trigger("/model rest", 3).expect("trigger");
        assert_eq!(t.query, "mo");
        assert_eq!(t.range, 0..3);
        assert!(detect_trigger("/model ", 7).is_none());
    }

    #[test]
    fn utf8_positions_are_safe() {
        let text = "héllo @café";
        let end = text.len();
        let t = detect_trigger(text, end).expect("trigger");
        assert_eq!(t.query, "café");
        assert_eq!(t.range, 7..end);
        assert!(detect_trigger(text, 2).is_none());
        assert!(detect_trigger(text, end + 1).is_none());
        let t = detect_trigger("a\u{3000}$日本", "a\u{3000}$日本".len()).expect("trigger");
        assert_eq!(t.query, "日本");
        assert_eq!(t.range.start, 1 + '\u{3000}'.len_utf8());
        assert!(detect_trigger("/日本", 2).is_none());
    }

    #[test]
    fn empty_and_plain_text_yield_nothing() {
        assert!(detect_trigger("", 0).is_none());
        assert!(detect_trigger("hello", 5).is_none());
        let bare = detect_trigger("/", 1).expect("bare slash");
        assert_eq!(bare.query, "");
    }

    #[test]
    fn registry_has_every_builtin() {
        let all: Vec<&str> = builtins().iter().map(|b| b.name).collect();
        assert_eq!(
            all,
            [
                "model", "mcp", "config", "compact", "handoff", "fork", "compare", "images", "ask",
                "schedule", "mode", "usage", "context", "rewind", "clear", "help"
            ]
        );
    }

    #[test]
    fn aliases_resolve() {
        let caps = Capabilities::claude();
        assert_eq!(
            resolve_alias("compress", &caps).map(|b| b.action),
            Some(BuiltinAction::Compact)
        );
        assert_eq!(
            resolve_alias("/NEW", &caps).map(|b| b.action),
            Some(BuiltinAction::NewThread)
        );
        assert_eq!(resolve_alias("clear", &caps).map(|b| b.name), Some("clear"));
        assert!(resolve_alias("nope", &caps).is_none());
    }

    #[test]
    fn alias_respects_capabilities() {
        assert!(resolve_alias("mcp", &Capabilities::claude()).is_some());
        assert!(resolve_alias("mcp", &Capabilities::agy()).is_none());
    }

    #[test]
    fn compact_text_follows_caps() {
        assert_eq!(
            compact_text(&Capabilities::claude(), "").as_deref(),
            Some("/compact")
        );
        assert_eq!(
            compact_text(&Capabilities::claude(), " keep the API notes ").as_deref(),
            Some("/compact keep the API notes")
        );
        assert_eq!(compact_text(&Capabilities::agy(), "x"), None);
        let mut caps = Capabilities::agy();
        caps.compact_command = Some("compress".to_owned());
        assert_eq!(compact_text(&caps, "").as_deref(), Some("/compress"));
    }

    #[test]
    fn compact_arguments_need_the_whole_command_word() {
        assert_eq!(compact_arguments(" /COMPACT "), Some(""));
        assert_eq!(compact_arguments("/compact\n keep  it "), Some("keep  it"));
        for no in ["", "/compactly", "please /compact", "/compact/x", "compact"] {
            assert_eq!(compact_arguments(no), None, "{no:?}");
        }
    }

    #[test]
    fn slash_names_are_the_first_word_only_and_never_a_path() {
        for (text, name) in [
            ("/model", "model"),
            ("/compact now", "compact"),
            ("  /usage", "usage"),
            ("/user:thing arg", "user:thing"),
        ] {
            assert_eq!(slash_name(text), Some(name), "{text}");
        }
        for no in [
            "",
            "/",
            "/home/me/file.rs explain",
            "/etc/",
            "/a.rs",
            "hello /model",
            "//x",
            "/é",
        ] {
            assert_eq!(slash_name(no), None, "{no}");
        }
    }

    #[test]
    fn a_command_is_missing_where_it_would_be_read_as_words() {
        let review = [cmd("Review", AgentCommandKind::Command)];
        let missing = |text: &'static str, driver| {
            missing_command(text, driver, &Capabilities::of(driver), &review)
        };
        for (driver, compacts, parses) in [
            (Driver::Claude, true, true),
            (Driver::Codex, true, false),
            (Driver::Local, false, false),
            (Driver::Agy, false, true),
        ] {
            let compact = missing("/compact notes", driver);
            assert_eq!(compact, (!compacts).then_some("compact"), "{driver:?}");
            let other = missing("/nope x", driver);
            assert_eq!(other, (!parses).then_some("nope"), "{driver:?}");
            for plain in ["/review 4", "/home/me/file.rs", "hello", "! ls"] {
                assert_eq!(missing(plain, driver), None, "{plain}");
            }
        }
    }

    #[test]
    fn unknown_commands_are_named_only_for_agents_that_parse_none() {
        let review = [cmd("Review", AgentCommandKind::Command)];
        for driver in Driver::ALL {
            let refused = matches!(driver, Driver::Codex | Driver::Local);
            assert_eq!(
                unknown_command("/nope x", driver, &[]),
                refused.then_some("nope"),
                "{driver:?}"
            );
            for known in ["/compact now", "/COMPRESS", "/model", "/mcp", "/review 4"] {
                assert_eq!(unknown_command(known, driver, &review), None, "{known}");
            }
            for plain in ["/home/me/file.rs explain", "hello", "/", "! ls"] {
                assert_eq!(unknown_command(plain, driver, &[]), None, "{plain}");
            }
        }
    }

    #[test]
    fn terminal_only_and_side_commands_never_shown() {
        let agent = [
            cmd("doctor", AgentCommandKind::TerminalOnly),
            cmd("side", AgentCommandKind::SideCommand),
            cmd("review", AgentCommandKind::Command),
        ];
        let items = completion_items(builtins(), &agent, &Capabilities::claude(), &slash(""));
        assert!(!names(&items).contains(&"doctor"));
        assert!(!names(&items).contains(&"side"));
        assert!(names(&items).contains(&"review"));
    }

    #[test]
    fn builtin_shadows_agent_command() {
        let agent = [
            cmd("model", AgentCommandKind::Command),
            cmd("compress", AgentCommandKind::Command),
        ];
        let items = completion_items(builtins(), &agent, &Capabilities::claude(), &slash(""));
        assert_eq!(names(&items).iter().filter(|n| **n == "model").count(), 1);
        assert!(!names(&items).contains(&"compress"));
        let model = items.iter().find(|i| i.name == "model").expect("model");
        assert_eq!(model.kind, CompletionKind::Builtin);
    }

    #[test]
    fn shadowing_holds_even_when_the_builtin_is_hidden() {
        let agent = [cmd("mcp", AgentCommandKind::Command)];
        let items = completion_items(builtins(), &agent, &Capabilities::agy(), &slash(""));
        assert!(!names(&items).contains(&"mcp"));
    }

    #[test]
    fn agent_commands_need_prompt_start() {
        let agent = [cmd("review", AgentCommandKind::Command)];
        let mut t = slash("");
        t.at_prompt_start = false;
        let items = completion_items(builtins(), &agent, &Capabilities::claude(), &t);
        assert!(!names(&items).contains(&"review"));
        assert!(names(&items).contains(&"model"));
    }

    #[test]
    fn builtins_without_capability_are_hidden() {
        let items = completion_items(builtins(), &[], &Capabilities::agy(), &slash(""));
        let n = names(&items);
        assert!(!n.contains(&"mcp"));
        assert!(n.contains(&"context"));
        assert!(n.contains(&"config"));
        assert!(n.contains(&"compact"));

        let mut no_context = Capabilities::agy();
        no_context.context_usage = false;
        let items = completion_items(builtins(), &[], &no_context, &slash(""));
        assert!(!names(&items).contains(&"context"));
    }

    /// Checks that `/fork` takes `worktree` as its one option.
    #[test]
    fn fork_takes_worktree_as_its_one_option() {
        assert_eq!(fork_place(""), Some(ForkPlace::Here));
        assert_eq!(fork_place("   "), Some(ForkPlace::Here));
        assert_eq!(fork_place("worktree"), Some(ForkPlace::Worktree));
        assert_eq!(fork_place(" WorkTree "), Some(ForkPlace::Worktree));
        for other in ["wt", "here", "worktree now", "-b x"] {
            assert_eq!(fork_place(other), None, "{other:?}");
        }
        let fork = builtins()
            .iter()
            .find(|b| b.action == BuiltinAction::Fork)
            .expect("fork");
        assert_eq!(fork.hint, None, "picking /fork still forks at once");
    }

    #[test]
    fn dollar_offers_skills_only() {
        let agent = [
            cmd("review", AgentCommandKind::Command),
            cmd("pdf", AgentCommandKind::Skill),
            cmd("doctor", AgentCommandKind::TerminalOnly),
        ];
        let t = Trigger {
            kind: TriggerKind::Skill,
            query: String::new(),
            range: 0..1,
            at_prompt_start: false,
        };
        let items = completion_items(builtins(), &agent, &Capabilities::claude(), &t);
        assert_eq!(names(&items), ["pdf"]);
        assert_eq!(items[0].insert_text, "$pdf ");
        assert_eq!(items[0].kind, CompletionKind::Skill);
    }

    #[test]
    fn file_trigger_has_no_items_here() {
        let t = Trigger {
            kind: TriggerKind::File,
            query: String::new(),
            range: 0..1,
            at_prompt_start: true,
        };
        assert!(completion_items(builtins(), &[], &Capabilities::claude(), &t).is_empty());
    }

    #[test]
    fn insert_text_and_hint() {
        let mut review = cmd("/review", AgentCommandKind::Command);
        review.argument_hint = Some("<pr>".to_owned());
        let items = completion_items(builtins(), &[review], &Capabilities::claude(), &slash(""));
        let handoff = items.iter().find(|i| i.name == "handoff").expect("handoff");
        assert_eq!(handoff.insert_text, "/handoff ");
        assert_eq!(handoff.hint.as_deref(), Some("<agent>"));
        let r = items.iter().find(|i| i.name == "review").expect("review");
        assert_eq!(r.insert_text, "/review ");
        assert_eq!(r.hint.as_deref(), Some("<pr>"));
    }

    #[test]
    fn score_tiers_match_t3() {
        let s = |v: &str, q: &str| score_query_match(v, q, &NAME_BASES, NAME_MARKERS);
        assert_eq!(s("model", "model"), Some(0));
        assert_eq!(s("model", "mo"), Some(2 + 3));
        assert_eq!(s("fix-bug", "bug"), Some(4 + 8 + 4));
        assert_eq!(s("remodel", "mod"), Some(6 + 4 + 4));
        assert_eq!(s("model", "mdl"), Some(100 + 6 + 2 + 2));
        assert_eq!(s("model", "xyz"), None);
        assert_eq!(s("", "a"), None);
        let d = |v: &str, q: &str| score_query_match(v, q, &DESCRIPTION_BASES, DESCRIPTION_MARKERS);
        assert_eq!(d("compact", "compact"), Some(20));
        assert_eq!(d("compact it", "comp"), Some(22 + 6));
        assert_eq!(d("show usage", "usage"), Some(24 + 10 + 5));
        assert_eq!(d("show usage", "mdl"), None);
    }

    #[test]
    fn exact_beats_prefix_beats_nearer_substring_matches() {
        let agent = [
            cmd("xmodel", AgentCommandKind::Command),
            cmd("my-model", AgentCommandKind::Command),
            cmd("modeling", AgentCommandKind::Command),
        ];
        let items = completion_items(builtins(), &agent, &Capabilities::claude(), &slash("model"));
        assert_eq!(names(&items), ["model", "modeling", "xmodel", "my-model"]);
    }

    #[test]
    fn leading_slashes_stripped_and_case_ignored() {
        let items = completion_items(builtins(), &[], &Capabilities::claude(), &slash("/MODEL"));
        assert_eq!(names(&items).first(), Some(&"model"));
    }

    /// Builds an item with only a kind and a name.
    fn completion(kind: CompletionKind, name: &str) -> CompletionItem {
        CompletionItem {
            kind,
            name: name.into(),
            description: String::new(),
            hint: None,
            insert_text: String::new(),
        }
    }

    #[test]
    fn ties_sort_by_kind_then_name() {
        let items = vec![
            completion(CompletionKind::Skill, "aaa"),
            completion(CompletionKind::Agent, "aaa"),
            completion(CompletionKind::Builtin, "aaa"),
            completion(CompletionKind::Agent, "aab"),
        ];
        let ranked = rank(items, "aa", &[]);
        let order: Vec<(CompletionKind, &str)> =
            ranked.iter().map(|i| (i.kind, i.name.as_str())).collect();
        assert_eq!(
            order,
            [
                (CompletionKind::Builtin, "aaa"),
                (CompletionKind::Agent, "aaa"),
                (CompletionKind::Agent, "aab"),
                (CompletionKind::Skill, "aaa"),
            ]
        );
    }

    #[test]
    fn description_matches_and_min_of_scores() {
        let mut review = cmd("review", AgentCommandKind::Command);
        review.description = Some("Check the pull request".to_owned());
        let items = completion_items(
            builtins(),
            &[review],
            &Capabilities::claude(),
            &slash("pull"),
        );
        assert_eq!(names(&items), ["review"]);
        let items = completion_items(builtins(), &[], &Capabilities::claude(), &slash("compact"));
        assert_eq!(names(&items), ["compact"]);
    }

    #[test]
    fn builtin_alias_matches_the_query() {
        let items = completion_items(builtins(), &[], &Capabilities::claude(), &slash("compress"));
        assert_eq!(names(&items).first(), Some(&"compact"));
    }

    #[test]
    fn fuzzy_matches_rank_last_and_nonmatches_drop() {
        let items = completion_items(builtins(), &[], &Capabilities::claude(), &slash("mdl"));
        assert_eq!(names(&items), ["model"]);
        let items = completion_items(builtins(), &[], &Capabilities::claude(), &slash("zzzz"));
        assert!(items.is_empty());
    }

    #[test]
    fn empty_query_keeps_registry_order() {
        let items = completion_items(builtins(), &[], &Capabilities::claude(), &slash(""));
        assert_eq!(items.len(), builtins().len());
        assert_eq!(names(&items).first(), Some(&"model"));
    }

    fn saved(name: &str) -> CompletionItem {
        CompletionItem {
            kind: CompletionKind::Saved,
            name: name.into(),
            description: format!("saved {name}"),
            hint: None,
            insert_text: format!("/{name} "),
        }
    }

    #[test]
    fn saved_prompts_rank_after_agent_commands_and_never_shadow_a_builtin() {
        let agent = [cmd("review", AgentCommandKind::Command)];
        let prompts = [
            saved("review"),
            saved("tidy"),
            saved("model"),
            saved("tidy"),
        ];
        let items = completion_items_with(
            builtins(),
            &agent,
            &prompts,
            &Capabilities::claude(),
            &slash(""),
        );
        let kinds: Vec<(CompletionKind, &str)> = items
            .iter()
            .filter(|i| i.kind != CompletionKind::Builtin)
            .map(|i| (i.kind, i.name.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                (CompletionKind::Agent, "review"),
                (CompletionKind::Saved, "review"),
                (CompletionKind::Saved, "tidy"),
            ]
        );
        let mixed = [saved("Tidy"), saved("tidy"), saved("/TIDY"), saved("MODEL")];
        let items =
            completion_items_with(builtins(), &[], &mixed, &Capabilities::claude(), &slash(""));
        let tidy: Vec<(&str, &str)> = items
            .iter()
            .filter(|i| i.kind == CompletionKind::Saved)
            .map(|i| (i.name.as_str(), i.insert_text.as_str()))
            .collect();
        assert_eq!(tidy, [("tidy", "/tidy ")]);
        assert_eq!(names(&items).iter().filter(|n| **n == "model").count(), 1);
        let items = completion_items_with(
            builtins(),
            &agent,
            &prompts,
            &Capabilities::claude(),
            &slash("review"),
        );
        let order: Vec<CompletionKind> = items.iter().map(|i| i.kind).collect();
        assert_eq!(order[..2], [CompletionKind::Agent, CompletionKind::Saved]);
        let mut t = slash("");
        t.at_prompt_start = false;
        let items = completion_items_with(builtins(), &[], &prompts, &Capabilities::claude(), &t);
        assert!(items.iter().all(|i| i.kind == CompletionKind::Builtin));
        let skill = Trigger {
            kind: TriggerKind::Skill,
            query: String::new(),
            range: 0..1,
            at_prompt_start: true,
        };
        assert!(
            completion_items_with(builtins(), &[], &prompts, &Capabilities::claude(), &skill)
                .is_empty()
        );
    }

    #[test]
    fn every_completion_kind_has_a_badge() {
        let index = |kind: CompletionKind| match kind {
            CompletionKind::Builtin => 0,
            CompletionKind::Agent => 1,
            CompletionKind::Skill => 2,
            CompletionKind::Saved => 3,
        };
        for (i, kind) in CompletionKind::ALL.into_iter().enumerate() {
            assert_eq!(index(kind), i);
            let (word, sigil) = kind.badge();
            assert!(!word.is_empty() && (sigil == '/' || sigil == '$'));
        }
        let mut sorted = CompletionKind::ALL;
        sorted.sort();
        assert_eq!(sorted, CompletionKind::ALL);
        let words: std::collections::HashSet<&str> =
            CompletionKind::ALL.iter().map(|k| k.badge().0).collect();
        assert_eq!(words.len(), CompletionKind::ALL.len());
    }

    #[test]
    fn unicode_names_rank_without_panicking() {
        let agent = [cmd("café-déjà", AgentCommandKind::Command)];
        let items = completion_items(builtins(), &agent, &Capabilities::claude(), &slash("déj"));
        assert_eq!(names(&items), ["café-déjà"]);
    }
}
