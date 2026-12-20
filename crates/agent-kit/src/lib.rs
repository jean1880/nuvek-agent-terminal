//! GTK-free git, checkpoint and session logic for agent-terminal.
//!
//! Blocking process and file I/O live here, never GTK: callers run the slow
//! parts through `gio::spawn_blocking`. Redaction is in `agent-core`.

pub mod attachments;
pub mod codex_docs;
pub mod commit;
pub mod delegation_client;
pub mod delegation_config;
pub mod diff;
pub mod difftool;
pub mod editdiff;
pub mod editor;
pub mod exec;
pub mod export;
pub mod filediff;
pub mod fsutil;
pub mod git;
pub mod github;
pub mod handoff;
pub mod headroom_probe;
mod heal_tail;
pub mod local_agent;
pub mod local_instructions;
pub mod local_mcp;
pub mod local_tools;
pub mod mcp_guardian;
pub mod mcp_transport;
pub mod merge;
pub mod native;
pub mod paths;
pub mod provider_key;
pub mod provider_models;
pub mod remote;
pub mod restore;
pub mod review_check;
pub mod search_backfill;
pub mod session_worktrees;
pub mod sessions;
pub mod store;
pub mod store_writer;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod uninstall;
pub mod update;
pub mod user_tags_file;
pub mod worktree;
