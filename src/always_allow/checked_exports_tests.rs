use std::os::unix::fs::PermissionsExt;

use super::checked_exports::{
    argv_needs_check, clean_codex_export, earlier_exports_question, EarlierExport, EarlierExports,
};
use super::*;

const TOML: &str = "[allow]\nshell = [\n]\nshell_exact = [\n]\n";
const EMPTY: &str = r#"{"permissions":{"allow":[]}}"#;

const HELD: &[&str] = &[
    "git status *",
    "git log -1",
    "/usr/bin/git diff *",
    "rg *",
    "rg TODO src",
    "env *",
    "timeout 5 git status",
    "watch 'git status'",
    "python3 *",
    "python3.12 *",
    "perf stat git status",
];

fn global(pattern: &str) -> Rule {
    let ctx = Context {
        driver: "claude",
        workspace: Path::new("/ws"),
        cwd: Some("/ws"),
        home: None,
        env: &[],
        own_env: &[],
    };
    Rule::new("*", "run_command", pattern)
        .and_then(|rule| rule.complete(&ctx))
        .expect(pattern)
}

fn kept(patterns: &[&str]) -> AlwaysRules {
    AlwaysRules {
        rules: patterns.iter().map(|p| global(p)).collect(),
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read")
}

fn allowed(path: &Path) -> Vec<String> {
    allow_list(&read(path))
}

/// The files another agent reads its approvals from, in a temporary home.
struct Agents {
    dir: tempfile::TempDir,
    source: PathBuf,
    codex: CodexTarget,
}

impl Agents {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tmp");
        let agents = Self {
            source: dir.path().join("permissions.toml"),
            codex: CodexTarget {
                home: dir.path().join("codex"),
                program: None,
                env: vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned())],
            },
            dir,
        };
        std::fs::create_dir_all(&agents.codex.home).expect("codex");
        agents.write(&agents.source, TOML);
        agents.write(&agents.claude(), EMPTY);
        agents.write(&agents.agy(), EMPTY);
        agents
    }

    fn write(&self, path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("write");
    }

    fn claude(&self) -> PathBuf {
        claude_settings(self.dir.path())
    }

    fn agy(&self) -> PathBuf {
        agy_settings(self.dir.path())
    }

    fn found(&self, rules: &AlwaysRules) -> Vec<EarlierExport> {
        rules
            .earlier_exports(Some(self.dir.path()), std::slice::from_ref(&self.source))
            .files
    }

    /// Saves `pattern` as a global rule and returns the rules file.
    fn store(&self, pattern: &str) -> PathBuf {
        let store = self.dir.path().join(FILE_NAME);
        AlwaysRules::remember(&store, global(pattern)).expect("saved");
        store
    }

    /// Runs one launch's review.
    fn launch(&self, store: &Path, codex: Result<(), &str>) -> Option<EarlierExports> {
        let codex = codex.map(|()| self.codex.clone()).map_err(str::to_owned);
        let sources = std::slice::from_ref(&self.source);
        review_earlier_exports(store, codex, Some(self.dir.path()), sources)
    }
}

#[test]
fn rules_that_can_start_git_or_ripgrep_need_the_check() {
    let needs = |pattern: &str| checked_exports::needs_check(&global(pattern));
    for pattern in HELD {
        assert!(needs(pattern), "{pattern}");
    }
    for pattern in ["ls *", "cargo test"] {
        assert!(!needs(pattern), "{pattern}");
    }
    assert!(argv_needs_check(&["bash".to_owned()], false));
    assert!(argv_needs_check(&[], false));
}

#[test]
fn permissions_toml_gets_no_rule_that_needs_the_check() {
    let agents = Agents::new();
    let rules = kept(&[HELD, &["ls *"]].concat());
    let added = rules.sync_permissions_toml(&agents.source, true);
    assert_eq!(added.expect("toml"), 1);
    assert_eq!(
        read(&agents.source),
        "[allow]\nshell = [\n    \"ls\",\n]\nshell_exact = [\n]\n"
    );
}

#[test]
fn claude_gets_no_rule_that_needs_the_check() {
    let agents = Agents::new();
    let rules = kept(&[HELD, &["ls *"]].concat());
    let added = rules.sync_claude_settings(&agents.claude(), true);
    assert_eq!(added.expect("claude"), 1);
    assert_eq!(allowed(&agents.claude()), ["Bash(ls:*)"]);
}

#[test]
fn antigravity_gets_no_rule_that_needs_the_check() {
    let agents = Agents::new();
    let rules = kept(&[HELD, &["ls *"]].concat());
    let added = rules.sync_agy_settings(&agents.agy(), true);
    assert_eq!(added.expect("agy"), 1);
    assert_eq!(allowed(&agents.agy()), ["command(ls)"]);
}

#[test]
fn codex_gets_no_rule_that_needs_the_check() {
    let rules = kept(&[HELD, &["ls *"]].concat());
    let plan = rules.codex_plan(&|p| Ok(vec![format!("/usr/bin/{p}")]));
    assert_eq!(plan.rules, [["ls".to_owned()]]);
}

#[test]
fn an_export_says_what_it_kept_here_and_is_then_in_sync() {
    let agents = Agents::new();
    let sources = std::slice::from_ref(&agents.source);
    let rules = kept(&["git status *", "rg *", "ls *"]);
    let home = Some(agents.dir.path());
    let exported = rules.export_agent_permissions(home, sources, None);
    let summary = exported.summary();
    assert!(
        summary.contains("kept 2 rules that may start another program here"),
        "{summary}"
    );
    let left = rules.collect_unexported_rules(home, sources);
    assert!(left.is_empty(), "{left:?}");
}

/// Only rules known to start nothing else, and named build steps, reach another agent.
#[test]
fn only_rules_known_to_be_safe_are_exported() {
    for pattern in [
        "find *",
        "find . -name x",
        "run0 *",
        "mawk *",
        "nawk *",
        "tmux *",
        "screen *",
        "luajit *",
        "pypy *",
        "pypy3 *",
        "direnv *",
        "expect *",
        "sshpass *",
        "made-up *",
        "made-up run git",
        "sort *",
        "cargo *",
        "cargo run *",
        "docker run x",
        "uv run *",
        "npm exec *",
        "make git",
        "make test git *",
        "make -f x test",
        "./ls *",
        "*",
    ] {
        let agents = Agents::new();
        let Ok(rule) = Rule::new("*", "run_command", pattern) else {
            continue;
        };
        let rules = AlwaysRules { rules: vec![rule] };
        let sources = std::slice::from_ref(&agents.source);
        rules.export_agent_permissions(Some(agents.dir.path()), sources, None);
        assert_eq!(read(&agents.source), TOML, "{pattern}");
        assert!(allowed(&agents.claude()).is_empty(), "{pattern}");
        assert!(allowed(&agents.agy()).is_empty(), "{pattern}");
        let plan = rules.codex_plan(&|p| Ok(vec![format!("/usr/bin/{p}")]));
        assert!(plan.rules.is_empty(), "{pattern}");
    }
    for pattern in [
        "ls *",
        "cat a",
        "grep -n x *",
        "cargo test",
        "cargo test --workspace",
    ] {
        let agents = Agents::new();
        let added = kept(&[pattern]).sync_permissions_toml(&agents.source, true);
        assert_eq!(added.expect("toml"), 1, "{pattern}");
    }
}

/// A build or test command reaches another agent only as that exact command.
#[test]
fn a_build_step_is_exported_only_as_an_exact_command() {
    for pattern in [
        "make test *",
        "cargo test *",
        "go test *",
        "npm test *",
        "just check *",
        "make test -f x.mk",
        "make test SHELL=./x",
        "go test -exec x",
        "cargo test --config x",
        "cargo test --config=x",
    ] {
        let agents = Agents::new();
        let rules = kept(&[pattern]);
        let sources = std::slice::from_ref(&agents.source);
        rules.export_agent_permissions(Some(agents.dir.path()), sources, None);
        assert_eq!(read(&agents.source), TOML, "{pattern}");
        assert!(allowed(&agents.claude()).is_empty(), "{pattern}");
        assert!(allowed(&agents.agy()).is_empty(), "{pattern}");
        let plan = rules.codex_plan(&|p| Ok(vec![format!("/usr/bin/{p}")]));
        assert!(plan.rules.is_empty(), "{pattern}");
    }
    let agents = Agents::new();
    let rules = kept(&["make test"]);
    let sources = std::slice::from_ref(&agents.source);
    rules.export_agent_permissions(Some(agents.dir.path()), sources, None);
    assert!(read(&agents.source).contains("shell_exact = [\n    \"make test\",\n]"));
    assert_eq!(allowed(&agents.claude()), ["Bash(make test)"]);
    assert!(allowed(&agents.agy()).is_empty());
    let plan = rules.codex_plan(&|p| Ok(vec![format!("/usr/bin/{p}")]));
    assert!(plan.rules.is_empty() && plan.exact == 1);
    assert!(EXPORT_WARNING.contains("only as that exact command"));
    let warning = export_warning(Some((&agents.codex, &plan)));
    assert!(warning.contains("Only rules for plain read commands are written to Codex"));
}

/// A Codex file that cannot be looked at is not taken for one that is missing.
#[test]
fn a_codex_file_that_cannot_be_looked_at_is_an_error() {
    let agents = Agents::new();
    assert_eq!(clean_codex_export(&agents.codex), Ok(0), "a missing file");
    let folder = agents.codex.rules_dir();
    agents.write(&agents.codex.export_file(), "");
    let mode = |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode));
    mode(0o000).expect("mode");
    let closed = std::fs::symlink_metadata(agents.codex.export_file()).is_err();
    let cleaned = clean_codex_export(&agents.codex);
    let store = agents.store("ls *");
    let asked = agents.launch(&store, Ok(()));
    mode(0o700).expect("mode");
    if closed {
        assert!(cleaned.is_err(), "{cleaned:?}");
        assert!(asked.is_none() && !exports_reviewed(&store));
    }
}

/// Entries in the user's own files are never removed without an answer.
#[test]
fn a_launch_never_removes_the_users_entries_by_itself() {
    let agents = Agents::new();
    let rules = kept(&["git status *"]);
    let text = r#"{"permissions":{"allow":["Bash(git status:*)"]}}"#;
    agents.write(&agents.claude(), text);
    let found = agents.found(&rules);
    assert_eq!(read(&agents.claude()), text);
    let question = earlier_exports_question(&found);
    let file = tilde(&agents.claude());
    assert!(question.contains(&format!("\n{file}\nBash(git status:*)")));
}

/// The question comes back at every launch until the user keeps the entries or they are gone.
#[test]
fn only_an_answer_that_took_effect_is_remembered() {
    let agents = Agents::new();
    let store = agents.store("git status *");
    let inline = "[allow]\nshell = [\"git status\", \"ls\"]\n";
    agents.write(&agents.source, inline);
    for _ in 0..2 {
        let found = agents.launch(&store, Ok(())).expect("asked");
        let left = found.remove(&store);
        assert_eq!(left.len(), 1, "{left:?}");
        let file = tilde(&agents.source);
        assert!(left[0].starts_with(&file), "{left:?}");
        assert!(left[0].ends_with("\nshell = \"git status\""), "{left:?}");
        assert_eq!(read(&agents.source), inline);
        assert!(!exports_reviewed(&store));
    }
    agents.write(
        &agents.source,
        "[allow]\nshell = [\n    \"git status\",\n]\n",
    );
    let found = agents.launch(&store, Ok(())).expect("asked again");
    assert!(found.remove(&store).is_empty());
    assert!(exports_reviewed(&store));

    let agents = Agents::new();
    let store = agents.store("git status *");
    agents.write(&agents.source, inline);
    assert!(agents.launch(&store, Ok(())).is_some());
    keep_earlier_exports(&store);
    assert!(agents.launch(&store, Ok(())).is_none());
    assert!(exports_reviewed(&store));
}

/// A Codex clean-up that failed is tried again, whatever the user answered.
#[test]
fn a_failed_codex_clean_up_is_tried_again() {
    let agents = Agents::new();
    let store = agents.store("git status *");
    let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let host = codex_rules::HostExecutable {
        name: "git".to_owned(),
        paths: vec!["/usr/bin/git".to_owned()],
    };
    let old = codex_rules::render(&[words(&["git", "status"])], &[host]).expect("old");
    agents.write(&agents.codex.export_file(), &old);
    assert!(agents.launch(&store, Err("no home")).is_none());
    assert!(!exports_reviewed(&store));
    assert_eq!(read(&agents.codex.export_file()), old);
    assert!(agents.launch(&store, Ok(())).is_none());
    assert!(exports_reviewed(&store));
    assert!(!read(&agents.codex.export_file()).contains("git"));
}

/// A file that cannot be read whole is looked at again at the next launch.
#[test]
fn an_unreadable_agent_file_is_looked_at_again() {
    let agents = Agents::new();
    let store = agents.store("git status *");
    agents.write(&agents.source, "[allow\nshell = [\"git status\"]\n");
    assert!(agents.launch(&store, Ok(())).is_none());
    assert!(!exports_reviewed(&store));
    agents.write(&agents.source, TOML);
    assert!(agents.launch(&store, Ok(())).is_none());
    assert!(exports_reviewed(&store));
}

/// Every valid layout of `permissions.toml` is found, and removed only when nothing else changes.
#[test]
fn an_earlier_export_is_found_in_any_layout() {
    let rules = kept(&["git status *"]);
    for (text, after) in [
        ("[allow]\nshell = [\"git status\"]\n", None),
        ("allow.shell = ['git status']\n", None),
        ("allow = { shell = [\"git status\"] }\n", None),
        ("[ allow ] # mine\n\"shell\" = [\"git\\u0020status\"]\n", None),
        ("[allow]\nshell = [\n  \"git status\", # mine\n]\n", None),
        (
            "[allow]\nnote = \"\"\"\nshell = [\n\"git status\"\n\"\"\"\nshell = [\n\"git status\",\n]\n",
            None,
        ),
        (
            "[allow]\nshell = [\n  \"git status\"\n]\n",
            Some("[allow]\nshell = [\n]\n"),
        ),
    ] {
        let agents = Agents::new();
        agents.write(&agents.source, text);
        let found = agents.found(&rules);
        assert_eq!(found.len(), 1, "{text}");
        assert_eq!(found[0].entries, ["shell = \"git status\""], "{text}");
        assert_eq!(found[0].remove().is_ok(), after.is_some(), "{text}");
        assert_eq!(read(&agents.source), after.unwrap_or(text));
    }
}

/// The question names every file and counts what it does not list.
#[test]
fn a_long_question_counts_what_it_leaves_out() {
    let export = |n: usize| EarlierExport {
        file: PathBuf::from("/x/settings.json"),
        entries: (0..n).map(|i| format!("entry{i}")).collect(),
    };
    assert!(!earlier_exports_question(&[export(12)]).contains("more"));
    let long = earlier_exports_question(&[export(14)]);
    assert!(long.ends_with("entry11\nand 2 more"), "{long}");
}

/// A linked settings file stays a link, and its target keeps its mode.
#[test]
fn a_removal_follows_a_link_and_keeps_the_mode() {
    let agents = Agents::new();
    let real = agents.dir.path().join("dotfiles/claude.json");
    agents.write(&real, r#"{"permissions":{"allow":["Bash(rg:*)"]}}"#);
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).expect("mode");
    std::fs::remove_file(agents.claude()).expect("old");
    std::os::unix::fs::symlink(&real, agents.claude()).expect("link");
    for export in agents.found(&kept(&["rg *"])) {
        export.remove().expect("removed");
    }
    let link = std::fs::symlink_metadata(agents.claude()).expect("link");
    assert!(link.is_symlink());
    assert!(allowed(&real).is_empty());
    let mode = std::fs::metadata(&real).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o644);
}

/// Only the entries that were shown are removed.
#[test]
fn earlier_exports_are_removed_when_the_user_says_so() {
    let agents = Agents::new();
    let rules = kept(&["git status *", "git log -1", "rg *", "ls *"]);
    agents.write(
        &agents.source,
        "[allow]\nshell = [\n    \"git status\",\n    \"git show\",\n    \"rg\",\n    \"ls\",\n]\n\
         shell_exact = [\n    \"git log -1\",\n]\n[deny]\nshell = [\n    \"rg\",\n]\n",
    );
    agents.write(
        &agents.claude(),
        r#"{"model":"m","permissions":{"allow":["Bash(git status:*)","Bash(git push:*)","Bash(rg:*)","Bash(git log -1)","Bash(ls:*)"],"deny":["Bash(rg:*)"]}}"#,
    );
    agents.write(
        &agents.agy(),
        r#"{"permissions":{"allow":["command(git status)","command(rg)","command(ls)"]}}"#,
    );
    let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let host = |name: &str| codex_rules::HostExecutable {
        name: name.to_owned(),
        paths: vec![format!("/usr/bin/{name}")],
    };
    let old = codex_rules::render(
        &[words(&["git", "status"]), words(&["env"]), words(&["ls"])],
        &[host("git"), host("env"), host("ls")],
    );
    agents.write(&agents.codex.export_file(), &old.expect("old"));

    assert_eq!(clean_codex_export(&agents.codex), Ok(2));
    assert_eq!(clean_codex_export(&agents.codex), Ok(0));
    let found = agents.found(&rules);
    let count: usize = found.iter().map(|f| f.entries.len()).sum();
    assert_eq!((found.len(), count), (3, 8), "{found:?}");
    for export in &found {
        export.remove().expect("removed");
    }
    assert!(agents.found(&rules).is_empty());
    assert_eq!(
        read(&agents.source),
        "[allow]\nshell = [\n    \"git show\",\n    \"ls\",\n]\nshell_exact = [\n]\n[deny]\n\
         shell = [\n    \"rg\",\n]\n"
    );
    assert_eq!(
        allowed(&agents.claude()),
        ["Bash(git push:*)", "Bash(ls:*)"]
    );
    let claude: Value = serde_json::from_str(&read(&agents.claude())).expect("json");
    assert_eq!(claude["model"], "m");
    assert_eq!(claude["permissions"]["deny"][0], "Bash(rg:*)");
    assert_eq!(allowed(&agents.agy()), ["command(ls)"]);
    let now = codex_rules::render(&[words(&["ls"])], &[host("ls")]).expect("new");
    assert_eq!(read(&agents.codex.export_file()), now);
}
