use crate::git::discover;
use agent_core::event::{Envelope, Event, ItemKind, ItemStatus};
use agent_core::session_worktrees::{
    claude_isolation_paths, merge, worktree_add_targets, worktree_add_targets_argv, Candidate,
    SessionWorktrees, Source,
};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_EDITED_DIRS: usize = 200;
pub const MAX_WORKERS: usize = 64;
pub const MAX_TOTAL_EVENTS: usize = 10_000;

/// A delegated worker as the resolver needs it: its name and the workspace it was stored with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerInput {
    pub name: String,
    pub workspace_json: String,
}

/// One thread's events and the folder its session started in.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ThreadEvents {
    pub folder: Option<PathBuf>,
    pub events: Vec<Envelope>,
}

/// What a thread's session leaves to read: its workers, each thread's events, and how many workers were not read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionInputs {
    pub workers: Vec<WorkerInput>,
    pub threads: Vec<ThreadEvents>,
    pub workers_left_out: usize,
    pub events_cut: bool,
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

pub(crate) fn lease_of(json: &str) -> Option<(PathBuf, Option<String>)> {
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

fn created_targets(input: &Value, base: &Path) -> Vec<PathBuf> {
    for key in ["CommandLine", "command", "cmd"] {
        match input.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                return worktree_add_targets(s, base);
            }
            Some(Value::Array(items)) if !items.is_empty() => {
                let argv: Option<Vec<String>> = items
                    .iter()
                    .map(|v| v.as_str().map(str::to_owned))
                    .collect();
                return argv.map_or_else(Vec::new, |a| worktree_add_targets_argv(&a, base));
            }
            _ => {}
        }
    }
    Vec::new()
}

/// The folder a tool call's relative paths start from: the one its input names, else `cwd`.
pub(crate) fn item_base(input: &Value, cwd: &Path) -> PathBuf {
    ["cwd", "Cwd", "workdir"]
        .iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .filter(|c| Path::new(c).is_absolute())
        .map_or_else(|| cwd.to_path_buf(), PathBuf::from)
}

/// The items of `events` that did nothing: a refused or failed one, a command only when git says it is fatal.
fn items_without_effect(events: &[Envelope]) -> HashSet<&str> {
    let mut commands: HashSet<&str> = HashSet::new();
    let mut out = HashSet::new();
    for envelope in events {
        let Some(item) = envelope.item.as_deref() else {
            continue;
        };
        match &envelope.event {
            Event::ItemStarted {
                kind: ItemKind::Command | ItemKind::Tool,
                ..
            } => {
                commands.insert(item);
            }
            Event::ItemCompleted {
                status,
                output,
                error,
            } => {
                let fatal = [output, error]
                    .into_iter()
                    .flatten()
                    .any(|text| text.contains("fatal:"));
                let nothing = match status {
                    ItemStatus::Completed | ItemStatus::Interrupted => false,
                    ItemStatus::Declined => true,
                    ItemStatus::Failed => !commands.contains(item) || fatal,
                };
                if nothing {
                    out.insert(item);
                }
            }
            _ => {}
        }
    }
    out
}

/// The files an edit's input names, relative ones from `base`.
pub(crate) fn edited_paths(input: &Value, base: &Path) -> Vec<PathBuf> {
    const KEYS: &[&str] = &[
        "file_path",
        "FilePath",
        "path",
        "Path",
        "file",
        "TargetFile",
        "target_file",
        "AbsolutePath",
        "absolute_path",
        "notebook_path",
    ];
    let mut named: Vec<String> = crate::editdiff::preview_from_input(input)
        .into_iter()
        .map(|edit| edit.path)
        .collect();
    named.extend(
        KEYS.iter()
            .filter_map(|k| input.get(*k).and_then(Value::as_str))
            .map(str::to_owned),
    );
    named
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .map(|p| base.join(p))
        .collect()
}

fn thread_paths(thread: &ThreadEvents, own_dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut cwd = thread
        .folder
        .clone()
        .unwrap_or_else(|| own_dir.to_path_buf());
    let mut edited: Vec<PathBuf> = Vec::new();
    let mut created: Vec<PathBuf> = Vec::new();
    let add = |into: &mut Vec<PathBuf>, paths: Vec<PathBuf>| {
        for path in paths {
            if !into.contains(&path) {
                into.push(path);
            }
        }
    };
    let without_effect = items_without_effect(&thread.events);
    let mut subagents: HashSet<&str> = HashSet::new();
    for envelope in &thread.events {
        let item = envelope.item.as_deref().unwrap_or_default();
        if without_effect.contains(item) {
            continue;
        }
        match &envelope.event {
            Event::SessionStarted { cwd: Some(c), .. } if Path::new(c).is_absolute() => {
                cwd = PathBuf::from(c);
            }
            Event::ItemStarted {
                kind,
                input: Some(input),
                ..
            } => {
                let base = item_base(input, &cwd);
                match kind {
                    ItemKind::FileChange => add(&mut edited, edited_paths(input, &base)),
                    ItemKind::Command | ItemKind::Tool => {
                        add(&mut created, created_targets(input, &base));
                    }
                    ItemKind::Subagent => {
                        subagents.insert(item);
                    }
                    _ => {}
                }
            }
            Event::ItemCompleted { output, error, .. } if subagents.contains(item) => {
                for text in [output, error].into_iter().flatten() {
                    add(&mut created, claude_isolation_paths(text));
                }
            }
            _ => {}
        }
    }
    (edited, created)
}

/// Every worktree the thread's session touched: its own folder, its workers' leases, repositories its edits reached and worktrees it created.
pub fn resolve(own_dir: &Path, inputs: &SessionInputs) -> SessionWorktrees {
    let mut candidates = Vec::new();
    let own_top = enclosing_toplevel(own_dir);
    if let Some(top) = &own_top {
        candidates.push(Candidate {
            path: top.clone(),
            source: Source::Own,
        });
    }
    for worker in &inputs.workers {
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
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut edited_tops: HashSet<PathBuf> = HashSet::new();
    let mut created_all: Vec<PathBuf> = Vec::new();
    for thread in &inputs.threads {
        let (edited, created) = thread_paths(thread, own_dir);
        for path in edited {
            let Some(dir) = path.ancestors().find(|a| a.is_dir()).map(Path::to_path_buf) else {
                continue;
            };
            if seen_dirs.len() >= MAX_EDITED_DIRS || !seen_dirs.insert(dir.clone()) {
                continue;
            }
            if let Some(top) = crate::diff::discover_enclosing_repo(&[dir]) {
                if edited_tops.insert(top.clone()) {
                    candidates.push(Candidate {
                        path: top,
                        source: Source::Edited,
                    });
                }
            }
        }
        created_all.extend(created);
    }
    for path in created_all {
        if let Some(top) = toplevel_itself(&path) {
            candidates.push(Candidate {
                path: top,
                source: Source::Created,
            });
        }
    }
    let mut found = merge(candidates);
    found.incomplete = inputs.workers_left_out > 0 || inputs.events_cut;
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{git, git_or_skip, init_repo_at};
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

    fn inputs(workers: &[WorkerInput], events: &[Envelope]) -> SessionInputs {
        SessionInputs {
            workers: workers.to_vec(),
            threads: vec![ThreadEvents {
                folder: None,
                events: events.to_vec(),
            }],
            workers_left_out: 0,
            events_cut: false,
        }
    }

    fn paths(found: &SessionWorktrees) -> Vec<PathBuf> {
        found.list.iter().map(|w| w.path.clone()).collect()
    }

    fn lease_json(path: &Path) -> String {
        json!({"kind": "isolated_worktree", "path": path, "base_commit": "abc123"}).to_string()
    }

    #[test]
    fn an_edit_or_worktree_that_did_not_happen_lists_nothing() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = real(tmp.path());
        let main = repo(&base, "main");
        let refused = repo(&base, "refused");
        let failed = repo(&base, "failed");
        let taken = repo(&base, "taken");
        let made = repo(&base, "made");
        let mentioned = repo(&main, ".claude/worktrees/agent-other");
        let done = |id: &str, status, output: &str| {
            Envelope::item_completed(id, status, Some(output), None)
        };
        let events = [
            edit("e1", &refused.join("a.txt")),
            done("e1", ItemStatus::Declined, ""),
            edit("e2", &failed.join("a.txt")),
            done("e2", ItemStatus::Failed, "no match"),
            command("c1", &format!("git worktree add {}", taken.display())),
            done("c1", ItemStatus::Failed, "fatal: already exists"),
            command(
                "c2",
                &format!("git worktree add {} && false", made.display()),
            ),
            done("c2", ItemStatus::Failed, "exit code 1"),
            command("c3", "git worktree list"),
            done(
                "c3",
                ItemStatus::Completed,
                &format!("{} abc", mentioned.display()),
            ),
        ];
        assert_eq!(paths(&resolve(&main, &inputs(&[], &events))), [main, made]);
    }

    #[test]
    fn resolve_finds_own_worker_edited_and_created_but_not_a_merely_linked_one() {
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
        let read_only = repo(&base, "read-only");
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
            Envelope::item_started(
                "r1",
                ItemKind::FileRead,
                "Read",
                Some(json!({ "file_path": read_only.join("a.txt") })),
                None,
            ),
            Envelope::new(Event::SessionStarted {
                native_id: "n".into(),
                model: None,
                cwd: Some(read_only.display().to_string()),
            }),
        ];
        let found = resolve(&main.join("."), &inputs(&workers, &events));
        assert_eq!(found.left_out, 0);
        assert_eq!(
            paths(&found),
            [main.clone(), lease.clone(), elsewhere.clone(), made.clone()],
            "{} is only linked",
            linked.display()
        );
        assert_eq!(found.list[0].sources, [Source::Own]);
        assert_eq!(
            found.list[1].sources,
            [Source::Worker {
                name: "reviewer".into(),
                base_commit: Some("abc123".into())
            }]
        );
        assert_eq!(found.list[2].sources, [Source::Edited]);
        assert_eq!(found.list[3].sources, [Source::Created]);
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
        let found = resolve(&main, &inputs(&workers, &events));
        assert!(paths(&found).contains(&lease));
        let isolated = found.list.iter().find(|w| w.path == iso).unwrap();
        assert!(isolated.sources.contains(&Source::Created));
    }

    #[test]
    fn resolve_reads_each_threads_relative_paths_against_its_own_folder() {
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
        let spaced = base.join("made space");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sp",
                spaced.to_str().unwrap(),
            ],
        );
        let argv = Envelope::item_started(
            "c",
            ItemKind::Command,
            "cmd",
            Some(json!({ "command": ["git", "worktree", "add", spaced.to_str().unwrap()] })),
            None,
        );
        let relative = |id: &str| {
            Envelope::item_started(
                id,
                ItemKind::FileChange,
                "Edit",
                Some(json!({ "file_path": "a.txt" })),
                None,
            )
        };
        let found = resolve(
            &main,
            &SessionInputs {
                workers: vec![WorkerInput {
                    name: "w".into(),
                    workspace_json: lease_json(&lease),
                }],
                threads: vec![
                    ThreadEvents {
                        folder: Some(main.clone()),
                        events: vec![argv],
                    },
                    ThreadEvents {
                        folder: Some(lease.clone()),
                        events: vec![relative("e")],
                    },
                ],
                workers_left_out: 2,
                events_cut: false,
            },
        );
        let lease_entry = found.list.iter().find(|w| w.path == lease).unwrap();
        assert!(lease_entry.sources.contains(&Source::Edited));
        let main_entry = found.list.iter().find(|w| w.path == main).unwrap();
        assert!(!main_entry.sources.contains(&Source::Edited));
        let spaced_entry = found.list.iter().find(|w| w.path == spaced).unwrap();
        assert!(spaced_entry.sources.contains(&Source::Created));
        assert_eq!(found.left_out, 0);
        assert!(found.incomplete);
    }

    #[test]
    fn resolve_flags_a_cut_event_budget_without_touching_the_overflow_count() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let main = repo(&real(tmp.path()), "main");
        let mut cut = inputs(&[], &[]);
        assert!(!resolve(&main, &cut).incomplete);
        cut.events_cut = true;
        let found = resolve(&main, &cut);
        assert!(found.incomplete);
        assert_eq!(found.left_out, 0);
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
        assert_eq!(
            resolve(&plain, &inputs(&[], &[])),
            SessionWorktrees::default()
        );
        let other = repo(&base, "other");
        let found = resolve(&plain, &inputs(&[], &[edit("e", &other.join("a.txt"))]));
        assert_eq!(paths(&found), [other]);
    }
}
