use crate::git::{discover, git_installed, git_raw, QUERY_TIMEOUT_SECS};
use agent_core::event::{Envelope, Event, ItemKind};
use agent_core::session_worktrees::{
    claude_isolation_paths, merge, worktree_add_targets, Candidate, SessionWorktrees, Source,
};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const MAX_EDITED_DIRS: usize = 200;

/// A delegated worker as the resolver needs it: its name and the workspace it was stored with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerInput {
    pub name: String,
    pub workspace_json: String,
}

/// Every worktree of the repository `dir` belongs to that exists on disk and is not prunable.
pub fn linked_worktrees(dir: &Path) -> Vec<PathBuf> {
    if !git_installed() {
        return Vec::new();
    }
    let Ok(stdout) = git_raw(
        dir,
        ["worktree", "list", "--porcelain"],
        &[],
        QUERY_TIMEOUT_SECS,
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for block in stdout
        .split(|b| *b == b'\n')
        .collect::<Vec<_>>()
        .split(|l| l.is_empty())
    {
        let path = block
            .iter()
            .find_map(|line| line.strip_prefix(b"worktree "))
            .map(|p| PathBuf::from(OsStr::from_bytes(p)));
        let skipped = block
            .iter()
            .any(|line| line.starts_with(b"prunable") || *line == b"bare");
        if let Some(path) = path {
            if !skipped && path.is_dir() {
                out.push(path);
            }
        }
    }
    out
}

/// The toplevel of the repository `dir` is in, when `dir` exists.
fn enclosing_toplevel(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    discover(dir).ok().flatten().map(|repo| repo.toplevel)
}

/// `path` as git names it, when `path` is itself a worktree's top folder.
fn toplevel_itself(path: &Path) -> Option<PathBuf> {
    let top = enclosing_toplevel(path)?;
    let same = std::fs::canonicalize(path).ok()? == std::fs::canonicalize(&top).ok()?;
    same.then_some(top)
}

fn lease_of(json: &str) -> Option<(PathBuf, Option<String>)> {
    let value: Value = serde_json::from_str(json).ok()?;
    let text = |v: &Value, key: &str| {
        v.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    let (path, base) = if let Some(kind) = value.get("kind").and_then(Value::as_str) {
        if kind != "isolated_worktree" {
            return None;
        }
        (text(&value, "path")?, text(&value, "base_commit"))
    } else {
        let lease = value
            .get("Lease")
            .or_else(|| value.get("lease"))
            .unwrap_or(&value);
        (text(lease, "worktree")?, text(lease, "base_commit"))
    };
    let expanded = crate::paths::expand_tilde(&path);
    Path::new(&expanded)
        .is_absolute()
        .then(|| (PathBuf::from(expanded), base))
}

fn command_text(input: &Value) -> Option<String> {
    for key in ["CommandLine", "command", "cmd"] {
        match input.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => return Some(s.clone()),
            Some(Value::Array(items)) if !items.is_empty() => {
                let words: Option<Vec<&str>> = items.iter().map(Value::as_str).collect();
                let words = words?;
                return Some(match words.as_slice() {
                    [_, flag, body] if flag.starts_with('-') && flag.contains('c') => {
                        (*body).to_owned()
                    }
                    _ => words.join(" "),
                });
            }
            _ => {}
        }
    }
    None
}

fn created_in(events: &[Envelope], start: &Path) -> Vec<PathBuf> {
    let mut cwd = start.to_path_buf();
    let mut out: Vec<PathBuf> = Vec::new();
    let mut add = |paths: Vec<PathBuf>| {
        for path in paths {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    };
    for envelope in events {
        match &envelope.event {
            Event::SessionStarted { cwd: Some(c), .. } if Path::new(c).is_absolute() => {
                cwd = PathBuf::from(c);
            }
            Event::ItemStarted {
                kind,
                input: Some(input),
                ..
            } => {
                if matches!(kind, ItemKind::Command | ItemKind::Tool) {
                    if let Some(command) = command_text(input) {
                        let base = ["cwd", "Cwd", "workdir"]
                            .iter()
                            .find_map(|k| input.get(*k).and_then(Value::as_str))
                            .filter(|c| Path::new(c).is_absolute())
                            .map_or_else(|| cwd.clone(), PathBuf::from);
                        add(worktree_add_targets(&command, &base));
                    }
                }
                add(claude_isolation_paths(&input.to_string()));
            }
            Event::ItemCompleted { output, error, .. } => {
                for text in [output, error].into_iter().flatten() {
                    add(claude_isolation_paths(text));
                }
            }
            _ => {}
        }
    }
    out
}

fn edited_toplevels(events: &[Envelope]) -> Vec<PathBuf> {
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut tops: HashSet<PathBuf> = HashSet::new();
    let mut order = Vec::new();
    for path in crate::diff::touched_paths_from_envelopes(events) {
        if !path.is_absolute() {
            continue;
        }
        let Some(dir) = path.ancestors().find(|a| a.is_dir()).map(Path::to_path_buf) else {
            continue;
        };
        if !seen_dirs.insert(dir.clone()) {
            continue;
        }
        if seen_dirs.len() > MAX_EDITED_DIRS {
            break;
        }
        if let Some(top) = crate::diff::discover_enclosing_repo(&[dir]) {
            if tops.insert(top.clone()) {
                order.push(top);
            }
        }
    }
    order
}

/// Every worktree the thread's session touched: its own folder, that repository's linked worktrees, its workers' leases, repositories its edits reached and worktrees it created.
pub fn resolve(own_dir: &Path, workers: &[WorkerInput], events: &[Envelope]) -> SessionWorktrees {
    let mut candidates = Vec::new();
    let own_top = enclosing_toplevel(own_dir);
    if let Some(top) = &own_top {
        candidates.push(Candidate {
            path: top.clone(),
            source: Source::Own,
        });
        for path in linked_worktrees(top) {
            if let Some(top) = toplevel_itself(&path) {
                candidates.push(Candidate {
                    path: top,
                    source: Source::Linked,
                });
            }
        }
    }
    for worker in workers {
        let Some((path, base_commit)) = lease_of(&worker.workspace_json) else {
            continue;
        };
        if let Some(top) = toplevel_itself(&path) {
            candidates.push(Candidate {
                path: top,
                source: Source::Worker {
                    name: worker.name.clone(),
                    base_commit,
                },
            });
        }
    }
    for top in edited_toplevels(events) {
        candidates.push(Candidate {
            path: top,
            source: Source::Edited,
        });
    }
    let start = own_top.as_deref().unwrap_or(own_dir);
    for path in created_in(events, start) {
        if let Some(top) = toplevel_itself(&path) {
            candidates.push(Candidate {
                path: top,
                source: Source::Created,
            });
        }
    }
    merge(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{git, git_or_skip, init_repo_at};
    use agent_core::event::ItemStatus;
    use serde_json::json;

    fn real(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    fn repo(tmp: &Path, name: &str) -> PathBuf {
        let dir = tmp.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        init_repo_at(&dir, &[("a.txt", b"a\n")]);
        real(&dir)
    }

    fn command(id: &str, command: &str) -> Envelope {
        Envelope::item_started(
            id,
            ItemKind::Command,
            "Bash",
            Some(json!({ "command": command })),
            None,
        )
    }

    fn edit(id: &str, path: &Path) -> Envelope {
        Envelope::item_started(
            id,
            ItemKind::FileChange,
            "Edit",
            Some(json!({ "file_path": path })),
            None,
        )
    }

    fn paths(found: &SessionWorktrees) -> Vec<PathBuf> {
        found.list.iter().map(|w| w.path.clone()).collect()
    }

    fn lease_json(path: &Path) -> String {
        json!({"kind": "isolated_worktree", "path": path, "base_commit": "abc123"}).to_string()
    }

    #[test]
    fn linked_worktrees_lists_each_and_skips_prunable_ones() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(tmp.path(), "main");
        let keep = real(tmp.path()).join("keep");
        let gone = real(tmp.path()).join("gone");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "keep",
                keep.to_str().unwrap(),
            ],
        );
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "gone",
                gone.to_str().unwrap(),
            ],
        );
        assert_eq!(
            linked_worktrees(&keep),
            [main.clone(), gone.clone(), keep.clone()]
        );
        std::fs::remove_dir_all(&gone).unwrap();
        assert_eq!(linked_worktrees(&main), [main.clone(), keep]);
        assert!(linked_worktrees(&real(tmp.path()).join("missing")).is_empty());
    }

    #[test]
    fn linked_worktrees_of_a_plain_folder_is_empty() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        assert!(linked_worktrees(tmp.path()).is_empty());
    }

    #[test]
    fn resolve_finds_own_linked_worker_edited_and_created() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = real(tmp.path());
        let main = repo(&base, "main");
        let linked = base.join("linked");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap(),
            ],
        );
        let lease = base.join("lease");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "lease",
                lease.to_str().unwrap(),
            ],
        );
        let elsewhere = repo(&base, "elsewhere");
        let made = base.join("made");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "made",
                made.to_str().unwrap(),
            ],
        );
        let workers = [
            WorkerInput {
                name: "reviewer".into(),
                workspace_json: lease_json(&lease),
            },
            WorkerInput {
                name: "gone".into(),
                workspace_json: lease_json(&base.join("nowhere")),
            },
            WorkerInput {
                name: "reader".into(),
                workspace_json: json!({"kind": "shared_read_only"}).to_string(),
            },
            WorkerInput {
                name: "broken".into(),
                workspace_json: "not json".into(),
            },
        ];
        let events = [
            edit("e1", &elsewhere.join("a.txt")),
            edit("e2", &elsewhere.join("deleted/new.txt")),
            command(
                "c1",
                &format!(
                    "git -C {} worktree add -b made {}",
                    main.display(),
                    made.display()
                ),
            ),
            command("c2", "git worktree add $HOME/skipped"),
        ];
        let found = resolve(&main.join("."), &workers, &events);
        assert_eq!(found.left_out, 0);
        assert_eq!(
            paths(&found),
            [
                main.clone(),
                lease.clone(),
                linked.clone(),
                made.clone(),
                elsewhere.clone()
            ]
        );
        assert_eq!(
            found.list[0].sources,
            [Source::Own, Source::Linked, Source::Edited]
        );
        assert_eq!(
            found.list[1].sources,
            [
                Source::Linked,
                Source::Worker {
                    name: "reviewer".into(),
                    base_commit: Some("abc123".into())
                }
            ]
        );
        assert_eq!(found.list[3].sources, [Source::Linked, Source::Created]);
        assert_eq!(found.list[4].sources, [Source::Edited]);
    }

    #[test]
    fn resolve_reads_a_lease_shape_and_a_claude_isolation_path() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = real(tmp.path());
        let main = repo(&base, "main");
        let lease = base.join("lease");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "lease",
                lease.to_str().unwrap(),
            ],
        );
        let iso = main.join(".claude/worktrees/agent-a1b2");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "iso", iso.to_str().unwrap()],
        );
        let workers = [WorkerInput {
            name: "w".into(),
            workspace_json: json!({"Lease": {
                "source_repo": main, "worktree": lease, "base_commit": "b", "allowed_relative": []
            }})
            .to_string(),
        }];
        let events = [
            Envelope::item_started("a", ItemKind::Subagent, "Agent", Some(json!({})), None),
            Envelope::item_completed(
                "a",
                ItemStatus::Completed,
                Some(&format!("worktree: {}", iso.display())),
                None,
            ),
        ];
        let found = resolve(&main, &workers, &events);
        assert!(paths(&found).contains(&lease));
        let isolated = found.list.iter().find(|w| w.path == iso).unwrap();
        assert!(isolated.sources.contains(&Source::Created));
    }

    #[test]
    fn resolve_outside_a_repository_has_only_what_the_events_reached() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = real(tmp.path());
        let plain = base.join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(resolve(&plain, &[], &[]), SessionWorktrees::default());
        let other = repo(&base, "other");
        let found = resolve(&plain, &[], &[edit("e", &other.join("a.txt"))]);
        assert_eq!(paths(&found), [other]);
    }
}
