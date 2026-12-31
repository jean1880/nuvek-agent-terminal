use super::checked_exports::{argv_needs_check, Retracted};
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
];

fn global(pattern: &str) -> Rule {
    let ctx = Context {
        driver: "claude",
        workspace: Path::new("/ws"),
        cwd: Some("/ws"),
        home: None,
        env: &[],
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

    fn store(&self) -> PathBuf {
        self.dir.path().join("state").join(FILE_NAME)
    }

    fn claude(&self) -> PathBuf {
        claude_settings(self.dir.path())
    }

    fn agy(&self) -> PathBuf {
        agy_settings(self.dir.path())
    }

    fn retract(&self) -> Retracted {
        AlwaysRules::retract_exports(
            &self.store(),
            Some(self.dir.path()),
            std::slice::from_ref(&self.source),
            Ok(&self.codex),
        )
        .expect("retract")
    }
}

#[test]
fn rules_that_can_start_git_or_ripgrep_need_the_check() {
    let needs = |pattern: &str| checked_exports::needs_check(&global(pattern));
    for pattern in HELD {
        assert!(needs(pattern), "{pattern}");
    }
    for pattern in ["ls *", "cargo test", "sed -n *", "env FOO=1 ls", "gitk *"] {
        assert!(!needs(pattern), "{pattern}");
    }
    assert!(argv_needs_check(&["bash".to_owned()], true));
    assert!(!argv_needs_check(&[], true));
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
        summary.contains("kept 2 rules that can start git or ripgrep here"),
        "{summary}"
    );
    let left = rules.collect_unexported_rules(home, sources);
    assert!(left.is_empty(), "{left:?}");
}

/// What an earlier version exported goes at the next launch, once, and nothing else does.
#[test]
fn earlier_exports_are_removed_once() {
    let agents = Agents::new();
    let mut rules = kept(&["git status *", "git log -1", "rg *", "ls *"]);
    let mut imported = global("git show *");
    imported.origin = "import".to_owned();
    rules.add(imported);
    std::fs::create_dir_all(agents.store().parent().expect("parent")).expect("state");
    rules.save(&agents.store()).expect("store");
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

    let done = agents.retract();
    assert_eq!(done.failed, Vec::<String>::new());
    assert_eq!(done.removed, 10);
    assert!(done.summary().expect("said").contains("10 earlier"));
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
    let left = AlwaysRules::open(&agents.store()).expect("open");
    assert_eq!(left, rules, "the app keeps its own rules");

    let again = r#"{"permissions":{"allow":["Bash(rg:*)"]}}"#;
    agents.write(&agents.claude(), again);
    assert_eq!(agents.retract(), Retracted::default());
    assert_eq!(read(&agents.claude()), again, "the user's later choice");
}

#[test]
fn earlier_exports_in_an_unreadable_file_are_tried_again() {
    let agents = Agents::new();
    std::fs::create_dir_all(agents.store().parent().expect("parent")).expect("state");
    kept(&["rg *"]).save(&agents.store()).expect("store");
    agents.write(&agents.claude(), "{ not json");
    let first = agents.retract();
    assert_eq!((first.removed, first.failed.len()), (0, 1), "{first:?}");
    assert_eq!(read(&agents.claude()), "{ not json");
    assert!(!exports_checked(&agents.store()));
    agents.write(
        &agents.claude(),
        r#"{"permissions":{"allow":["Bash(rg:*)"]}}"#,
    );
    assert_eq!(agents.retract().removed, 1);
    assert!(exports_checked(&agents.store()));
}
