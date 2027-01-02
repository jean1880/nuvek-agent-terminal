use std::collections::HashMap;
use std::path::Path;

const TEST_FOLDERS: [&str; 10] = [
    "test",
    "tests",
    "__tests__",
    "spec",
    "specs",
    "testdata",
    "fixtures",
    "snapshots",
    "__snapshots__",
    "e2e",
];
const TEST_STEMS: [&str; 3] = ["test", "tests", "conftest"];
const TEST_ENDINGS: [&str; 10] = [
    "_test", "_tests", "-test", "-tests", ".test", ".tests", "_spec", "-spec", ".spec", ".cy",
];

/// One of the two sides of a merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Ours,
    Theirs,
}

/// A line of a file, and whose it is where both sides changed the same lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Line<'a> {
    pub text: &'a str,
    pub clash: Option<Side>,
}

/// Returns whether a file's or a module's name says that it holds tests.
pub(super) fn is_test_name(name: &str) -> bool {
    name.starts_with("test_")
        || TEST_STEMS.contains(&name)
        || TEST_ENDINGS.iter().any(|end| name.ends_with(end))
        || ["Test", "Tests"].iter().any(|end| {
            name.strip_suffix(end)
                .is_some_and(|rest| rest.ends_with(|c: char| c.is_ascii_lowercase()))
        })
}

/// Returns whether a file holds nothing but tests, or what they need, by its place or its name.
pub(super) fn is_test_file(path: &str) -> bool {
    let path = Path::new(path);
    let in_folder = path.parent().is_some_and(|dir| {
        dir.iter()
            .any(|part| TEST_FOLDERS.iter().any(|name| part == *name))
    });
    let stem = path.file_stem().map(|s| s.to_string_lossy());
    in_folder || stem.is_some_and(|stem| is_test_name(&stem))
}

/// Returns whether a file is Rust by its name.
pub(super) fn is_rust(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|e| e == "rs")
}

/// Returns the lines of a file of tests that is not Rust without the blank ones, or nothing when both sides changed one.
pub(super) fn tests_in<'a>(path: &str, lines: &[Line<'a>]) -> Option<Vec<&'a str>> {
    if !is_test_file(path) {
        return Some(Vec::new());
    }
    if lines.iter().any(|line| line.clash.is_some()) {
        return None;
    }
    let texts = lines.iter().map(|line| line.text.trim_end());
    Some(texts.filter(|text| !text.is_empty()).collect())
}

/// Returns a whole file's lines, none of which is a clash.
pub(super) fn plain(text: &str) -> Vec<Line<'_>> {
    text.lines()
        .map(|text| Line { text, clash: None })
        .collect()
}

/// Returns a file as one side has it where both changed the same lines.
pub(super) fn as_one_side(lines: &[Line<'_>], side: Side) -> String {
    lines
        .iter()
        .filter(|line| line.clash.is_none_or(|of| of == side))
        .flat_map(|line| [line.text, "\n"])
        .collect()
}

/// Returns the first line that stands more often in one list than in another.
fn first_beyond<'a>(lines: &[&'a str], other: &[&str]) -> Option<&'a str> {
    let mut left: HashMap<&str, usize> = HashMap::new();
    for line in other {
        *left.entry(line).or_default() += 1;
    }
    let mut lines = lines.iter().copied();
    lines.find(|line| match left.get_mut(line) {
        Some(times) if *times > 0 => {
            *times -= 1;
            false
        }
        _ => true,
    })
}

/// Says how the tests of an answer differ from those it had to keep, if they do.
pub(super) fn difference(path: &str, kept: &[&str], now: &[&str]) -> Option<String> {
    if kept == now {
        return None;
    }
    if let Some(line) = first_beyond(kept, now) {
        return Some(format!(
            "It removed or changed a line of the tests in {path}: {}",
            line.trim()
        ));
    }
    Some(match first_beyond(now, kept) {
        Some(line) => format!("It added a line to the tests in {path}: {}", line.trim()),
        None => format!("It changed the order of the tests in {path}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_files_are_known_by_their_place_or_name() {
        for path in [
            "tests/a.rs",
            "src/x/tests/b.json",
            "src/tests.rs",
            "pkg/a_test.go",
            "web/a.spec.ts",
            "test_a.py",
            "conftest.py",
            "src/UserServiceTests.cs",
        ] {
            assert!(is_test_file(path), "{path}");
        }
        for path in ["src/latest.rs", "src/contest.py", "a.rs", "docs/testing.md"] {
            assert!(!is_test_file(path), "{path}");
        }
    }

    #[test]
    fn a_changed_test_line_is_named_and_a_clash_in_a_test_is_not_judged() {
        let kept = ["a", "b", "c"];
        assert_eq!(difference("t", &kept, &kept), None);
        for (now, says) in [
            (&["a", "c"][..], "removed or changed"),
            (&["a", "b", "c", "d"], "added a line"),
            (&["a", "c", "b"], "changed the order"),
        ] {
            let why = difference("t", &kept, now).unwrap();
            assert!(why.contains(says), "{why}");
        }
        let why = difference("t", &["a", "b"], &["b", "a", "b", "a"]).unwrap();
        assert!(why.ends_with("t: b"), "{why}");
        let numbers: Vec<String> = (0..200_000).map(|n| n.to_string()).collect();
        let many: Vec<&str> = numbers.iter().map(String::as_str).collect();
        let turned: Vec<&str> = many.iter().rev().copied().collect();
        let begun = std::time::Instant::now();
        let why = difference("t", &many, &turned).unwrap();
        assert!(why.contains("changed the order"), "{why}");
        assert!(begun.elapsed().as_secs() < 5);
        let mut lines = plain("a\n\nb\n");
        assert_eq!(tests_in("a_test.go", &lines), Some(vec!["a", "b"]));
        assert_eq!(tests_in("a.go", &lines), Some(Vec::new()));
        lines[0].clash = Some(Side::Ours);
        assert_eq!(tests_in("a_test.go", &lines), None);
        assert_eq!(as_one_side(&lines, Side::Ours), "a\n\nb\n");
        assert_eq!(as_one_side(&lines, Side::Theirs), "\nb\n");
    }
}
