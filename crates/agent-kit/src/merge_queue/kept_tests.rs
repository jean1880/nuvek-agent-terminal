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
const HIDES_RUST_TESTS: [&str; 6] = ["#[cfg", "cfg!", "#![", "/*", "*/", "macro_rules!"];
const RAW_TEXT_STARTS: [&str; 2] = ["r\"", "r#"];

/// A line of a file, and whether it stands where both sides changed the same lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Line<'a> {
    pub text: &'a str,
    pub clash: bool,
}

/// Returns whether a file holds nothing but tests, or what they need, by its place or its name.
pub(super) fn is_test_file(path: &str) -> bool {
    let path = Path::new(path);
    let in_folder = path.parent().is_some_and(|dir| {
        dir.iter()
            .any(|part| TEST_FOLDERS.iter().any(|name| part == *name))
    });
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    in_folder
        || stem.starts_with("test_")
        || TEST_STEMS.contains(&stem.as_str())
        || TEST_ENDINGS.iter().any(|end| stem.ends_with(end))
        || ["Test", "Tests"].iter().any(|end| {
            stem.strip_suffix(end)
                .is_some_and(|rest| rest.ends_with(|c: char| c.is_ascii_lowercase()))
        })
}

fn is_rust(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|e| e == "rs")
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Returns whether a line is a Rust attribute that makes what follows it a test.
fn marks_a_test(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("#[")
        && !line.contains("not(test")
        && line
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|word| matches!(word, "test" | "rstest" | "proptest" | "test_case"))
}

/// Returns for each line whether it belongs to a test.
fn marked(path: &str, lines: &[Line<'_>]) -> Vec<bool> {
    if is_test_file(path) {
        return vec![true; lines.len()];
    }
    let mut marks = vec![false; lines.len()];
    if !is_rust(path) {
        return marks;
    }
    let mut at = 0;
    while at < lines.len() {
        if !marks_a_test(lines[at].text) {
            at += 1;
            continue;
        }
        let depth = indent(lines[at].text);
        let mut in_item = false;
        while at < lines.len() {
            marks[at] = true;
            let text = lines[at].text.trim();
            let outer = !text.is_empty() && indent(lines[at].text) <= depth;
            at += 1;
            if in_item {
                if outer && text.starts_with(['}', ')', ']']) && !text.ends_with('{') {
                    break;
                }
            } else if !(text.is_empty() || text.starts_with("#[") || text.starts_with("//")) {
                if outer && (text.ends_with(';') || text.ends_with('}')) {
                    break;
                }
                in_item = true;
            }
        }
    }
    marks
}

/// Returns the lines of a file's tests without the blank ones, or nothing when both sides changed one of them.
pub(super) fn tests_in<'a>(path: &str, lines: &[Line<'a>]) -> Option<Vec<&'a str>> {
    let marks = marked(path, lines);
    let tests = || lines.iter().zip(&marks).filter(|(_, is_test)| **is_test);
    if tests().any(|(line, _)| line.clash) {
        return None;
    }
    Some(
        tests()
            .map(|(line, _)| line.text.trim_end())
            .filter(|text| !text.is_empty())
            .collect(),
    )
}

/// Returns a whole file's lines, none of which is a clash.
pub(super) fn plain(text: &str) -> Vec<Line<'_>> {
    text.lines()
        .map(|text| Line { text, clash: false })
        .collect()
}

/// Returns the Rust modules a file brings into the build from other files.
pub(super) fn modules(path: &str, text: &str) -> Vec<String> {
    if !is_rust(path) {
        return Vec::new();
    }
    text.lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.trim().strip_suffix(';')?.split_whitespace().collect();
            match words[..] {
                [.., "mod", name] if !line.trim_start().starts_with("//") => Some(name.to_owned()),
                _ => None,
            }
        })
        .collect()
}

/// Returns whether a line starts a raw string, which can swallow the lines after it.
fn starts_raw_text(line: &str) -> bool {
    RAW_TEXT_STARTS.iter().any(|start| {
        line.match_indices(start).any(|(at, _)| {
            !line[..at]
                .trim_end_matches(['b', 'c'])
                .ends_with(|c: char| c.is_alphanumeric() || c == '_')
        })
    })
}

/// Returns the first line `now` holds more often than `before` that could keep a Rust test from being built.
pub(super) fn hiding_line<'a>(path: &str, before: &str, now: &'a str) -> Option<&'a str> {
    if !is_rust(path) {
        return None;
    }
    let times = |text: &str, line: &str| text.lines().filter(|l| l.trim() == line).count();
    now.lines().map(str::trim).find(|line| {
        (HIDES_RUST_TESTS.iter().any(|token| line.contains(token)) || starts_raw_text(line))
            && times(now, line) > times(before, line)
    })
}

/// Says how the tests of an answer differ from those it had to keep, if they do.
pub(super) fn difference(path: &str, kept: &[&str], now: &[&str]) -> Option<String> {
    if kept == now {
        return None;
    }
    let mut left = now.to_vec();
    for line in kept {
        match left.iter().position(|l| l == line) {
            Some(at) => {
                left.remove(at);
            }
            None => {
                return Some(format!(
                    "It removed or changed a line of the tests in {path}: {}",
                    line.trim()
                ))
            }
        }
    }
    Some(match left.first() {
        Some(line) => format!("It added a line to the tests in {path}: {}", line.trim()),
        None => format!("It changed the order of the tests in {path}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "use a::b;

#[cfg(test)]
thread_local! {
    static HOOK: u8 = 1;
}

#[cfg(not(test))]
fn real() {}

fn shipped() {
    work();
}

#[cfg(test)]
mod helpers;

#[cfg(test)]
mod tests {
    #[test]
    fn it_works() {
        assert!(shipped());
    }
}

fn after() {}
";

    #[test]
    fn the_tests_inside_a_rust_file_are_told_from_its_code() {
        let tests = tests_in("src/a.rs", &plain(FILE)).unwrap();
        for line in [
            "    static HOOK: u8 = 1;",
            "mod helpers;",
            "        assert!(shipped());",
        ] {
            assert!(tests.contains(&line), "{line}: {tests:?}");
        }
        for line in ["fn real() {}", "    work();", "fn after() {}", "use a::b;"] {
            assert!(!tests.contains(&line), "{line}: {tests:?}");
        }
        assert_eq!(tests_in("src/a.py", &plain(FILE)), Some(Vec::new()));
        let lone = "#[tokio::test]\nasync fn a(\n    x: u8,\n) {\n    b();\n}\nfn c() {}\n";
        assert_eq!(tests_in("a.rs", &plain(lone)).unwrap().len(), 6);
    }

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
        let mut lines = plain(FILE);
        lines[10].clash = true;
        assert!(tests_in("src/a.rs", &lines).is_some());
        let at = lines.iter().position(|l| l.text.contains("assert!"));
        lines[at.unwrap()].clash = true;
        assert_eq!(tests_in("src/a.rs", &lines), None);
    }

    #[test]
    fn a_new_line_that_could_hide_a_test_is_found_and_a_known_one_is_not() {
        let hidden = FILE.replace("use a::b;", "use a::b;\n#[cfg(any())]");
        assert_eq!(hiding_line("a.rs", FILE, &hidden), Some("#[cfg(any())]"));
        assert_eq!(hiding_line("a.rs", &hidden, &hidden), None);
        assert_eq!(hiding_line("a.py", FILE, &hidden), None);
        let raw = "const X: &str = r#\"\nlet why = \"an error\";\n";
        assert_eq!(hiding_line("a.rs", "", raw), raw.lines().next());
        assert_eq!(hiding_line("a.rs", raw.lines().next().unwrap(), raw), None);
        let list = "mod a;\npub(crate) mod b;\n// mod c;\nmod d { }\n";
        assert_eq!(modules("lib.rs", list), ["a", "b"]);
    }
}
