//! Pure agent-terminal logic: no GTK, no process spawning, no file I/O.
//!
//! Everything here is plain data in, plain data out, so it is unit-tested
//! without a display, a repository or a filesystem.
//!
//! Several modules port logic from T3 Code (MIT, Copyright (c) 2026 T3 Tools Inc.); see
//! THIRD_PARTY.md at the repository root.

pub mod a11y_announce;
pub mod activity;
pub mod adapter;
pub mod agent_command;
pub mod agy;
pub mod ask_several;
pub mod attachment;
pub mod caps;
pub mod catalog;
pub mod claude;
pub mod codex;
pub mod codex_rules;
pub mod commands;
pub mod commit_message;
pub mod compare;
pub mod context_meter;
pub mod delegation;
pub mod event;
pub mod export;
pub mod fence;
pub mod fork_compare;
pub mod form;
pub mod git_command;
pub mod handoff_budget;
pub mod headroom_probe;
pub mod import;
pub mod limit_wait;
pub mod line_split;
pub mod local_agent;
pub mod local_context;
pub mod local_mcp;
pub mod model_tags;
pub mod panel_layout;
pub mod provider;
pub mod question_extract;
pub mod quota;
pub mod redact;
pub mod remote;
pub mod review;
pub mod saved_prompts;
pub mod schedule;
pub mod search_query;
pub mod sensitive;
pub mod serde_name;
pub mod session_worktrees;
pub mod shell_words;
pub mod spend;
pub mod terminal_excerpt;
#[cfg(test)]
mod test_support;
pub mod text;
pub mod thread_error;
pub mod thread_tag;
pub mod tool_title;
pub mod transition;
pub mod user_tags;
