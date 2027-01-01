use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::kept_tests::{difference, hiding_line, modules, plain, tests_in, Line};
use super::scratch::{pair, said, text, Scratch};
use crate::git::failure_message;

pub(super) const MAX_DIFF_BYTES: usize = 64 * 1024;
const REGULAR: [&str; 2] = ["100644", "100755"];
const GONE: &str = "000000";

/// The merge an agent starts from, with its conflicts marked, and what its answer must keep.
#[derive(Debug)]
pub(super) struct Start {
    pub commit: String,
    pub conflicts: Vec<String>,
    before: String,
    tip: String,
    either_changed: BTreeSet<String>,
    kept: BTreeMap<String, Kept>,
}

/// What a file in conflict must still hold once it is resolved.
#[derive(Debug, Default)]
struct Kept {
    tests: Vec<String>,
    modules: Vec<String>,
    marked: bool,
}

/// An agent's work as the queue took it: a tree, or why there is none to test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Taken {
    pub answer: Result<String, String>,
    pub test_changes: String,
}

/// One file that differs between two trees.
struct Changed {
    path: String,
    old_mode: String,
    new_mode: String,
}

/// Returns the parts of git's output between NUL bytes, or nothing when one is not text.
fn parts(bytes: &[u8]) -> Option<Vec<&str>> {
    let text = std::str::from_utf8(bytes).ok()?;
    Some(
        text.strip_suffix('\0')
            .unwrap_or(text)
            .split('\0')
            .collect(),
    )
}

fn odd_name() -> String {
    "A file name is not valid text, which an agent cannot be asked about.".to_owned()
}

/// Returns the lines of a file both sides' conflicting lines are kept in, or nothing when its marks cannot be read.
fn with_both_sides<'a>(marked: &'a str, before: &str, tip: &str) -> Option<Vec<Line<'a>>> {
    let (open, close) = (format!("<<<<<<< {before}"), format!(">>>>>>> {tip}"));
    let mut out = Vec::new();
    let mut lines = marked.lines();
    while let Some(line) = lines.next() {
        if !line.starts_with(&open) {
            out.push(Line {
                text: line,
                clash: false,
            });
            continue;
        }
        let block: Vec<&str> = lines
            .by_ref()
            .take_while(|l| !l.starts_with(&close))
            .collect();
        let only = |found: &dyn Fn(&str) -> bool| {
            let mut at = (0..block.len()).filter(|n| found(block[*n]));
            at.next().filter(|_| at.next().is_none())
        };
        let base = only(&|l| l.starts_with("||||||| "))?;
        let middle = only(&|l| l == "=======").filter(|at| *at > base)?;
        let clash = middle > base + 1;
        let sides = block[..base].iter().chain(&block[middle + 1..]);
        out.extend(sides.map(|text| Line { text, clash }));
    }
    Some(out)
}

/// Merges what three versions of a file list, as git merges lines that do not conflict.
fn merged_list(base: &[String], ours: &[String], theirs: &[String]) -> Vec<String> {
    let all: BTreeSet<&String> = ours.iter().chain(theirs).collect();
    all.into_iter()
        .filter(|name| !base.contains(name) || (ours.contains(name) && theirs.contains(name)))
        .cloned()
        .collect()
}

/// Cuts a text at a line near `most` bytes, and says so.
pub(super) fn head_text(text: &str, most: usize) -> String {
    let clean = agent_core::redact::redact(text);
    if clean.len() <= most {
        return clean;
    }
    let cut = &clean[..clean.floor_char_boundary(most)];
    let whole = cut.rfind('\n').map_or(cut, |end| &cut[..end]);
    format!("{whole}\n[the rest is left out]\n")
}

impl Scratch<'_> {
    /// Returns a file of a commit or tree, or nothing when it has none there or it is not text.
    fn file(&self, tree: &str, path: &str) -> Result<Option<String>, String> {
        let listed = self.run(
            &["--literal-pathspecs", "ls-tree", "-z", tree, "--", path],
            &[],
        )?;
        if !listed.status.success() {
            return Err(failure_message(&listed.stderr));
        }
        let entry = String::from_utf8_lossy(&listed.stdout).into_owned();
        match entry.split_whitespace().nth(2) {
            Some(blob) => self.blob(blob),
            None => Ok(None),
        }
    }

    fn blob(&self, id: &str) -> Result<Option<String>, String> {
        let out = self.run(&["cat-file", "blob", id], &[])?;
        if out.status.success() {
            Ok(String::from_utf8(out.stdout).ok())
        } else {
            Err(failure_message(&out.stderr))
        }
    }

    /// Returns each file that differs between two trees, or nothing when a name is not text.
    fn changed(&self, old: &str, new: &str) -> Result<Option<Vec<Changed>>, String> {
        let args = ["diff-tree", "-r", "-z", "--raw", "--no-renames", old, new];
        let out = self.run(&args, &[])?;
        if !out.status.success() {
            return Err(failure_message(&out.stderr));
        }
        let Some(parts) = parts(&out.stdout) else {
            return Ok(None);
        };
        Ok(Some(
            parts
                .as_chunks::<2>()
                .0
                .iter()
                .filter_map(|[modes, path]| {
                    let mut modes = modes.trim_start_matches(':').split(' ');
                    Some(Changed {
                        path: path.to_string(),
                        old_mode: modes.next()?.to_owned(),
                        new_mode: modes.next()?.to_owned(),
                    })
                })
                .collect(),
        ))
    }

    /// Makes the commit an agent starts from, or says why the merge is not one for an agent.
    pub fn start(&self, before: &str, tip: &str) -> Result<Result<Start, String>, String> {
        let out = self.run(
            &[
                "-c",
                "merge.conflictStyle=diff3",
                "merge-tree",
                "-z",
                "--write-tree",
                before,
                tip,
            ],
            &[self.writes_to_repo(), pair("GIT_ATTR_SOURCE", before)],
        )?;
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(said(&out));
        }
        let Some(parts) = parts(&out.stdout) else {
            return Ok(Err(odd_name()));
        };
        let tree = parts.first().copied().unwrap_or_default();
        let mut stages: BTreeMap<&str, BTreeMap<&str, (&str, &str)>> = BTreeMap::new();
        for part in parts.iter().skip(1).take_while(|part| !part.is_empty()) {
            let Some((about, path)) = part.split_once('\t') else {
                return Err("Git described a conflict in a way the queue does not know".to_owned());
            };
            if let [mode, blob, stage] = about.split(' ').collect::<Vec<_>>()[..] {
                stages.entry(path).or_default().insert(stage, (mode, blob));
            }
        }
        let base = text(&self.run(&["merge-base", before, tip], &[])?.stdout);
        let mut either_changed = BTreeSet::new();
        for side in [before, tip] {
            let Some(changed) = self.changed(&base, side)? else {
                return Ok(Err(odd_name()));
            };
            either_changed.extend(changed.into_iter().map(|c| c.path));
        }
        let mut kept = BTreeMap::new();
        for (path, versions) in &stages {
            match self.kept_of(tree, path, versions, before, tip)? {
                Ok(keep) => kept.insert((*path).to_owned(), keep),
                Err(why) => return Ok(Err(why)),
            };
        }
        let commit = self.commit(tree, before, tip, "Merge with its conflicts marked")?;
        Ok(Ok(Start {
            commit,
            conflicts: kept.keys().cloned().collect(),
            before: before.to_owned(),
            tip: tip.to_owned(),
            either_changed,
            kept,
        }))
    }

    /// Returns what the file `path`, in conflict, must keep, or why nobody but the user can say.
    fn kept_of(
        &self,
        tree: &str,
        path: &str,
        versions: &BTreeMap<&str, (&str, &str)>,
        before: &str,
        tip: &str,
    ) -> Result<Result<Kept, String>, String> {
        if versions.values().any(|(mode, _)| !REGULAR.contains(mode)) {
            return Ok(Err(format!("{path} is not a plain file on both sides.")));
        }
        let mut lists = Vec::new();
        for stage in ["1", "2", "3"] {
            let text = match versions.get(stage) {
                Some((_, blob)) => match self.blob(blob)? {
                    Some(text) => text,
                    None => return Ok(Err(format!("{path} is not a text file."))),
                },
                None => String::new(),
            };
            lists.push(modules(path, &text));
        }
        let marked = self.file(tree, path)?.unwrap_or_default();
        let Some(lines) = with_both_sides(&marked, before, tip) else {
            return Ok(Err(format!("The conflict in {path} cannot be read.")));
        };
        let whole = versions.len() == 3;
        if whole && lines.len() == marked.lines().count() {
            return Ok(Err(format!("{path} cannot be merged as text.")));
        }
        Ok(match tests_in(path, &lines) {
            Some(tests) if whole || tests.is_empty() => Ok(Kept {
                tests: tests.into_iter().map(str::to_owned).collect(),
                modules: merged_list(&lists[0], &lists[1], &lists[2]),
                marked: lines.len() != marked.lines().count(),
            }),
            _ => Err(format!(
                "Both sides changed the same tests in {path}, and only you can say which are right."
            )),
        })
    }

    /// Reads the files an agent left in its worktree as a tree, running nothing of theirs.
    fn read_worktree(
        &self,
        start: &Start,
        worktree: &Path,
    ) -> Result<Result<String, String>, String> {
        if worktree.canonicalize().ok().as_deref() != Some(worktree) || !worktree.is_dir() {
            return Ok(Err("The agent's worktree is gone.".to_owned()));
        }
        let env = [
            self.writes_to_repo(),
            pair("GIT_WORK_TREE", &worktree.to_string_lossy()),
            pair(
                "GIT_INDEX_FILE",
                &self.git_dir().join("answer").to_string_lossy(),
            ),
        ];
        let begun = self.run(&["read-tree", "--reset", &start.commit], &env)?;
        if !begun.status.success() {
            return Err(failure_message(&begun.stderr));
        }
        let added = self.run(&["add", "-A"], &env)?;
        if !added.status.success() {
            return Ok(Err(format!(
                "The agent's files could not be read: {}",
                failure_message(&added.stderr)
            )));
        }
        let tree = self.run(&["write-tree"], &env)?;
        if tree.status.success() {
            Ok(Ok(text(&tree.stdout)))
        } else {
            Err(failure_message(&tree.stderr))
        }
    }

    /// Takes what an agent left in its worktree, and checks it without trusting a word of the agent's.
    pub fn take(&self, start: &Start, worktree: &Path) -> Result<Taken, String> {
        let refused = |why: String| Taken {
            answer: Err(why),
            test_changes: String::new(),
        };
        let tree = match self.read_worktree(start, worktree)? {
            Ok(tree) => tree,
            Err(why) => return Ok(refused(why)),
        };
        let Some(changed) = self.changed(&start.commit, &tree)? else {
            return Ok(refused(odd_name()));
        };
        if changed.is_empty() {
            return Ok(refused("The agent changed nothing.".to_owned()));
        }
        let (why, with_tests) = self.judge(start, &tree, &changed)?;
        Ok(Taken {
            test_changes: self.diff(&start.commit, &tree, &with_tests)?,
            answer: why.map_or(Ok(tree), Err),
        })
    }

    /// Returns why a tree is no answer, if so, and which changed files hold tests.
    fn judge(
        &self,
        start: &Start,
        tree: &str,
        changed: &[Changed],
    ) -> Result<(Option<String>, Vec<String>), String> {
        let mut why = None;
        let mut with_tests = Vec::new();
        let mut refuse = |reason: String| {
            why.get_or_insert(reason);
        };
        for file in changed {
            let path = &file.path;
            if !start.either_changed.contains(path) && !start.kept.contains_key(path) {
                refuse(format!(
                    "It changed {path}, which neither side had changed."
                ));
            }
            let kept_mode = file.old_mode == GONE || file.old_mode == file.new_mode;
            let plain_file = REGULAR.contains(&file.new_mode.as_str()) && kept_mode;
            if file.new_mode != GONE && !plain_file {
                refuse(format!("It changed what kind of file {path} is."));
                continue;
            }
            let was = self.file(&start.commit, path)?;
            let now = match self.file(tree, path)? {
                None if file.new_mode != GONE => {
                    refuse(format!("{path} is no longer a text file."));
                    continue;
                }
                now => now.unwrap_or_default(),
            };
            let was = was.unwrap_or_default();
            let clean = || Kept {
                tests: owned(tests_in(path, &plain(&was))),
                modules: modules(path, &was),
                marked: false,
            };
            let made;
            let kept = match start.kept.get(path) {
                Some(kept) => kept,
                None => {
                    made = clean();
                    &made
                }
            };
            let tests = owned(tests_in(path, &plain(&now)));
            if !(tests.is_empty() && kept.tests.is_empty()) {
                with_tests.push(path.clone());
            }
            let left = [&start.before, &start.tip];
            let marks = ["<<<<<<< ", ">>>>>>> "];
            if now.lines().any(|line| {
                let mut ends = marks.iter().zip(left);
                ends.any(|(mark, side)| {
                    line.strip_prefix(mark)
                        .is_some_and(|rest| rest.starts_with(side.as_str()))
                })
            }) {
                refuse(format!("It left a conflict in {path}."));
                continue;
            }
            let (old, new): (Vec<&str>, Vec<&str>) = (
                kept.tests.iter().map(String::as_str).collect(),
                tests.iter().map(String::as_str).collect(),
            );
            if let Some(reason) = difference(path, &old, &new) {
                refuse(reason);
            }
            let listed = modules(path, &now);
            if let Some(gone) = kept.modules.iter().find(|name| !listed.contains(name)) {
                refuse(format!(
                    "It took the module {gone} out of {path}, and its tests with it."
                ));
            }
            if let Some(line) = hiding_line(path, &was, &now) {
                refuse(format!(
                    "It added a line to {path} that could hide tests from the build: {line}"
                ));
            }
        }
        let touched = |path: &String| changed.iter().any(|file| file.path == *path);
        let marked = start.kept.iter().filter(|(_, kept)| kept.marked);
        for (path, _) in marked.filter(|(path, _)| !touched(path)) {
            refuse(format!("It left the conflict in {path} as it was."));
        }
        Ok((why, with_tests))
    }

    /// Returns what changed between two trees in `paths`, for the user to read.
    fn diff(&self, old: &str, new: &str, paths: &[String]) -> Result<String, String> {
        if paths.is_empty() {
            return Ok(String::new());
        }
        let mut args = vec![
            "--literal-pathspecs",
            "diff-tree",
            "-r",
            "-p",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            old,
            new,
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let out = self.run(&args, &[])?;
        if out.status.success() {
            let all = String::from_utf8_lossy(&out.stdout);
            Ok(head_text(&all, MAX_DIFF_BYTES))
        } else {
            Err(failure_message(&out.stderr))
        }
    }

    /// Returns the subjects of the commits one side has and the other has not, newest first.
    pub fn subjects(&self, side: &str, other: &str) -> Result<String, String> {
        let range = format!("{other}..{side}");
        let args = [
            "log",
            "--no-merges",
            "--format=- %s",
            "-n",
            "20",
            &range,
            "--",
        ];
        let out = self.run(&args, &[])?;
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
    }
}

/// Returns lines as texts of their own, none when there are none to speak of.
fn owned(lines: Option<Vec<&str>>) -> Vec<String> {
    lines
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_are_kept_in_order_and_a_clash_is_marked() {
        let text = "a\n<<<<<<< aaa\nours\n||||||| 123\n=======\ntheirs\n>>>>>>> bbb\nz\n\
                    <<<<<<< aaa\n1\n||||||| 123\n0\n=======\n2\n>>>>>>> bbb\n";
        let lines = with_both_sides(text, "aaa", "bbb").unwrap();
        let read: Vec<(&str, bool)> = lines.iter().map(|l| (l.text, l.clash)).collect();
        assert_eq!(
            read,
            [
                ("a", false),
                ("ours", false),
                ("theirs", false),
                ("z", false),
                ("1", true),
                ("2", true)
            ]
        );
        let unclear = text.replacen("ours", "ours\n=======", 1);
        assert_eq!(with_both_sides(&unclear, "aaa", "bbb"), None);
        assert_eq!(with_both_sides(text, "ccc", "bbb").unwrap().len(), 15);
    }

    #[test]
    fn a_module_either_side_added_stays_and_one_a_side_removed_goes() {
        let list = |names: &str| names.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let merged = merged_list(&list("a b"), &list("a b c"), &list("a d"));
        assert_eq!(merged, list("a c d"));
    }

    #[test]
    fn a_long_diff_keeps_its_start_to_a_whole_line() {
        let text = "line one\nline two\nline three\n";
        assert_eq!(head_text(text, 100), text);
        assert_eq!(
            head_text(text, 20),
            "line one\nline two\n[the rest is left out]\n"
        );
    }
}
