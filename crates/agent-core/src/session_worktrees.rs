use crate::agent_command::segments;
use crate::shell_words::{basename, is_assignment};
use std::path::{Component, Path, PathBuf};

/// How many worktrees one thread lists.
pub const MAX_WORKTREES: usize = 32;

const MAX_DEPTH: usize = 4;

/// How a session came to touch a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Own,
    Linked,
    Worker {
        name: String,
        base_commit: Option<String>,
    },
    Edited,
    Created,
}

impl Source {
    fn rank(&self) -> u8 {
        match self {
            Source::Own => 0,
            Source::Linked => 1,
            Source::Worker { .. } => 2,
            Source::Edited => 3,
            Source::Created => 4,
        }
    }
}

/// A worktree path and the way it was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub source: Source,
}

/// A worktree and every way it was found, the thread's own folder first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionWorktree {
    pub path: PathBuf,
    pub sources: Vec<Source>,
}

/// The worktrees a thread touched, capped, with how many were left out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionWorktrees {
    pub list: Vec<SessionWorktree>,
    pub left_out: usize,
}

/// Joins candidates by path: the own folder first, then linked, worker, edited and created ones, at most `MAX_WORKTREES`.
pub fn merge(candidates: Vec<Candidate>) -> SessionWorktrees {
    let mut ordered = candidates;
    ordered.sort_by_key(|c| c.source.rank());
    let mut all: Vec<SessionWorktree> = Vec::new();
    for Candidate { path, source } in ordered {
        match all.iter_mut().find(|w| w.path == path) {
            Some(found) => {
                if !found.sources.contains(&source) {
                    found.sources.push(source);
                }
            }
            None => all.push(SessionWorktree {
                path,
                sources: vec![source],
            }),
        }
    }
    let left_out = all.len().saturating_sub(MAX_WORKTREES);
    all.truncate(MAX_WORKTREES);
    SessionWorktrees {
        list: all,
        left_out,
    }
}

/// A short display name: the worker's name for a worker lease, else the folder's name.
pub fn label(worktree: &SessionWorktree, own: &Path) -> String {
    if let Some(Source::Worker { name, .. }) = worktree
        .sources
        .iter()
        .find(|s| matches!(s, Source::Worker { .. }))
    {
        if !name.trim().is_empty() && !worktree.sources.contains(&Source::Own) {
            return name.clone();
        }
    }
    let folder = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
    };
    let Some(name) = folder(&worktree.path) else {
        return worktree.path.display().to_string();
    };
    if worktree.path != own && folder(own).as_deref() == Some(name.as_str()) {
        if let Some(parent) = worktree.path.parent().and_then(folder) {
            return format!("{parent}/{name}");
        }
    }
    name
}

/// Words saying why a worktree is listed.
pub fn source_words(source: &Source) -> &'static str {
    match source {
        Source::Own => "this thread's folder",
        Source::Linked => "linked worktree",
        Source::Worker { .. } => "delegated worker's lease",
        Source::Edited => "edited by the agent",
        Source::Created => "created by the session",
    }
}

/// The paths the `git worktree add` commands in `command` create, read as a shell would, from `cwd`.
pub fn worktree_add_targets(command: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect(command, cwd, 0, &mut out);
    out
}

fn collect(command: &str, cwd: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH {
        return;
    }
    let (commands, _) = segments(command);
    let mut here = cwd.to_path_buf();
    for words in &commands {
        let mut i = 0;
        while words.get(i).is_some_and(|w| is_assignment(w)) {
            i += 1;
        }
        let Some(program) = words.get(i) else {
            continue;
        };
        match basename(program) {
            "cd" => {
                if let Some(dir) = words.get(i + 1).and_then(|d| resolve(&here, d)) {
                    here = dir;
                }
            }
            "git" => {
                if let Some(target) = git_add_target(&words[i + 1..], &here) {
                    if !out.contains(&target) {
                        out.push(target);
                    }
                }
            }
            shell if ["sh", "bash", "zsh", "dash", "ksh", "ash"].contains(&shell) => {
                if let Some(body) = shell_body(&words[i + 1..]) {
                    collect(body, &here, depth + 1, out);
                }
            }
            _ => {}
        }
    }
}

fn shell_body(args: &[String]) -> Option<&str> {
    let at = args
        .iter()
        .position(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('c'))?;
    args.get(at + 1).map(String::as_str)
}

fn git_add_target(args: &[String], cwd: &Path) -> Option<PathBuf> {
    let mut here = cwd.to_path_buf();
    let mut i = 0;
    while let Some(word) = args.get(i) {
        if word == "-C" {
            here = resolve(&here, args.get(i + 1)?)?;
            i += 2;
        } else if word == "-c" || word == "--git-dir" || word == "--work-tree" {
            i += 2;
        } else if word.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    if args.get(i)? != "worktree" || args.get(i + 1)? != "add" {
        return None;
    }
    let mut j = i + 2;
    let mut path = None;
    while let Some(word) = args.get(j) {
        j += 1;
        if word == "--" {
            path = args.get(j);
            break;
        }
        if matches!(word.as_str(), "-b" | "-B" | "--reason") {
            j += 1;
        } else if !word.starts_with('-') || word == "-" {
            path = Some(word);
            break;
        }
    }
    resolve(&here, path?)
}

fn resolve(base: &Path, word: &str) -> Option<PathBuf> {
    if word.is_empty() || word.contains(['$', '`']) || word.starts_with('~') {
        return None;
    }
    Some(normalise(&base.join(word)))
}

fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The Claude isolation worktrees (`.claude/worktrees/agent-…`) a piece of text names.
pub fn claude_isolation_paths(text: &str) -> Vec<PathBuf> {
    const MARK: &str = "/.claude/worktrees/agent-";
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(MARK) {
        let mark = from + at;
        let tail = mark + MARK.len();
        let end = text[tail..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .map_or(text.len(), |n| tail + n);
        let start = text[..mark]
            .rfind(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '=' | ':' | '(' | ',')
            })
            .map_or(0, |n| n + 1);
        let path = PathBuf::from(&text[start..end]);
        if path.is_absolute() && !out.contains(&path) {
            out.push(path);
        }
        from = end.max(tail);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(path: &str, source: Source) -> Candidate {
        Candidate {
            path: PathBuf::from(path),
            source,
        }
    }

    fn worker(name: &str) -> Source {
        Source::Worker {
            name: name.into(),
            base_commit: None,
        }
    }

    fn targets(command: &str) -> Vec<PathBuf> {
        worktree_add_targets(command, Path::new("/repo"))
    }

    #[test]
    fn merge_puts_own_first_and_keeps_every_source() {
        let merged = merge(vec![
            cand("/c", Source::Created),
            cand("/b", Source::Edited),
            cand("/b", Source::Linked),
            cand("/a", Source::Own),
            cand("/a", Source::Edited),
            cand("/w", worker("x")),
        ]);
        let paths: Vec<_> = merged
            .list
            .iter()
            .map(|w| w.path.to_str().unwrap())
            .collect();
        assert_eq!(paths, ["/a", "/b", "/w", "/c"]);
        assert_eq!(merged.list[0].sources, [Source::Own, Source::Edited]);
        assert_eq!(merged.list[1].sources, [Source::Linked, Source::Edited]);
        assert_eq!(merged.left_out, 0);
    }

    #[test]
    fn merge_drops_a_repeated_source() {
        let merged = merge(vec![cand("/a", Source::Edited), cand("/a", Source::Edited)]);
        assert_eq!(merged.list[0].sources, [Source::Edited]);
    }

    #[test]
    fn merge_caps_and_counts_the_rest() {
        let many: Vec<_> = (0..MAX_WORKTREES + 5)
            .map(|n| cand(&format!("/w{n}"), Source::Edited))
            .collect();
        let merged = merge(many);
        assert_eq!(merged.list.len(), MAX_WORKTREES);
        assert_eq!(merged.left_out, 5);
        assert_eq!(merge(Vec::new()), SessionWorktrees::default());
    }

    #[test]
    fn merge_keeps_own_when_it_is_listed_last_of_many() {
        let mut many: Vec<_> = (0..40)
            .map(|n| cand(&format!("/w{n}"), Source::Created))
            .collect();
        many.push(cand("/own", Source::Own));
        let merged = merge(many);
        assert_eq!(merged.list[0].path, PathBuf::from("/own"));
        assert_eq!(merged.left_out, 41 - MAX_WORKTREES);
    }

    #[test]
    fn labels_name_the_folder_or_the_worker() {
        let own = Path::new("/home/me/repo");
        let plain = |p: &str, s: Source| SessionWorktree {
            path: p.into(),
            sources: vec![s],
        };
        assert_eq!(label(&plain("/home/me/repo", Source::Own), own), "repo");
        assert_eq!(
            label(&plain("/home/me/other", Source::Linked), own),
            "other"
        );
        assert_eq!(
            label(&plain("/tmp/lease-1", worker("reviewer")), own),
            "reviewer"
        );
        assert_eq!(
            label(&plain("/tmp/wt/repo", Source::Linked), own),
            "wt/repo"
        );
        assert_eq!(label(&plain("/", Source::Edited), own), "/");
    }

    #[test]
    fn source_words_differ() {
        let all = [
            Source::Own,
            Source::Linked,
            worker("w"),
            Source::Edited,
            Source::Created,
        ];
        let words: std::collections::HashSet<_> = all.iter().map(source_words).collect();
        assert_eq!(words.len(), all.len());
    }

    #[test]
    fn add_targets_read_plain_and_relative_paths() {
        assert_eq!(targets("git worktree add ../wt"), [PathBuf::from("/wt")]);
        assert_eq!(
            targets("git worktree add /tmp/wt main"),
            [PathBuf::from("/tmp/wt")]
        );
        assert_eq!(targets("git worktree list"), Vec::<PathBuf>::new());
        assert_eq!(targets("git status"), Vec::<PathBuf>::new());
    }

    #[test]
    fn add_targets_skip_options_and_their_operands() {
        assert_eq!(
            targets("git worktree add -b feature --reason 'why not' /tmp/a origin/main"),
            [PathBuf::from("/tmp/a")]
        );
        assert_eq!(
            targets("git worktree add --detach -f /tmp/b"),
            [PathBuf::from("/tmp/b")]
        );
        assert_eq!(
            targets("git worktree add -- /tmp/-odd"),
            [PathBuf::from("/tmp/-odd")]
        );
        assert!(targets("git worktree add -B x").is_empty());
    }

    #[test]
    fn add_targets_follow_dash_c_and_cd() {
        assert_eq!(
            targets("git -C /srv/app worktree add ../app-wt"),
            [PathBuf::from("/srv/app-wt")]
        );
        assert_eq!(
            targets("git -C sub -c user.name=x worktree add wt"),
            [PathBuf::from("/repo/sub/wt")]
        );
        assert_eq!(
            targets("cd /srv/app && git worktree add wt"),
            [PathBuf::from("/srv/app/wt")]
        );
    }

    #[test]
    fn add_targets_read_chains_quotes_and_wrappers() {
        assert_eq!(
            targets(
                "git worktree add \"/tmp/with space\" && echo ok; git worktree add '/tmp/b' | cat"
            ),
            [PathBuf::from("/tmp/with space"), PathBuf::from("/tmp/b")]
        );
        assert_eq!(
            targets("bash -lc 'git worktree add /tmp/c'"),
            [PathBuf::from("/tmp/c")]
        );
        assert_eq!(
            targets("GIT_TRACE=1 git worktree add /tmp/d"),
            [PathBuf::from("/tmp/d")]
        );
    }

    #[test]
    fn add_targets_skip_what_cannot_be_resolved() {
        assert!(targets("git worktree add $HOME/wt").is_empty());
        assert!(targets("git worktree add \"$DIR/wt\"").is_empty());
        assert!(targets("git worktree add `mktemp -d`").is_empty());
        assert!(targets("git worktree add ~/wt").is_empty());
        assert!(targets("git worktree add").is_empty());
    }

    #[test]
    fn isolation_paths_are_found_in_text() {
        let text = "created worktree at /home/me/repo/.claude/worktrees/agent-a1b2c3d4 on branch x; \
                    also \"/other/.claude/worktrees/agent-ff\" and /home/me/repo/.claude/worktrees/agent-a1b2c3d4/src";
        assert_eq!(
            claude_isolation_paths(text),
            [
                PathBuf::from("/home/me/repo/.claude/worktrees/agent-a1b2c3d4"),
                PathBuf::from("/other/.claude/worktrees/agent-ff"),
            ]
        );
        assert!(claude_isolation_paths("nothing here").is_empty());
    }
}
