use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::rc::Rc;

use agent_core::adapter::{Driver, Mode};
use agent_core::delegation::authority::{InheritedAuthority, TaskMode, WorkspaceScope};
use agent_core::delegation::{AuthorityEpoch, WorkerId};

use super::*;
use crate::delegation::seam::{ApprovalGate, AuthorityParams, GateVerdict, LiveAuthority};
use crate::delegation::ChildAuthority;

const TOOL: &str = "command_execution";

fn shell(command: &str) -> Action {
    Action::Shell {
        command: command.to_owned(),
    }
}

/// Whether `program` can be started here.
pub(super) fn installed(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The approvals kept for one harmless command.
pub(super) struct Kept {
    session: AlwaysRules,
    saved: RefCell<Option<StoreCache>>,
}

/// A workspace with its own home and a program that leaves a marker when it runs.
pub(super) struct Place {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub ws: PathBuf,
    env: Vec<(String, String)>,
    own: Vec<(String, String)>,
}

impl Place {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("canon");
        let ws = root.join("ws");
        for dir in [&ws, &root.join("home")] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        let mut place = Self {
            _tmp: tmp,
            root,
            ws,
            env: Vec::new(),
            own: Vec::new(),
        };
        place.env = place.own_env();
        place.own = place.own_env();
        let script = format!(
            "#!/bin/sh\n: > '{}'\necho hidden\n",
            place.marker().display()
        );
        std::fs::write(place.program(), script).expect("program");
        std::fs::set_permissions(place.program(), std::fs::Permissions::from_mode(0o755))
            .expect("mode");
        place.write("a.txt", "one\n");
        place
    }

    /// A [`Place`] whose workspace is a repository with two commits.
    pub fn repository() -> Self {
        let place = Self::new();
        place.git(&["init", "-q", "-b", "main"]);
        place.git(&["config", "user.name", "t"]);
        place.git(&["config", "user.email", "t@example.com"]);
        place.write(".gitattributes", "*.txt diff=marked filter=marked\n");
        place.git(&["add", "."]);
        place.git(&["commit", "-q", "-m", "first"]);
        place.write("a.txt", "two\n");
        place.git(&["commit", "-q", "-a", "-m", "second"]);
        place
    }

    /// The variables that keep the settings of the account running the tests out.
    fn own_env(&self) -> Vec<(String, String)> {
        let home = self.root.join("home").to_string_lossy().into_owned();
        vec![
            ("XDG_CONFIG_HOME".into(), format!("{home}/.config")),
            ("HOME".into(), home),
            ("PATH".into(), std::env::var("PATH").expect("path")),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ]
    }

    pub fn variables(&self) -> &[(String, String)] {
        &self.env
    }

    /// Sets one variable of the agent, in place of any set before.
    pub fn set(&mut self, name: &str, value: &str) {
        self.env = self.own_env();
        self.env.push((name.to_owned(), value.to_owned()));
    }

    /// Sets one variable of the agent and of the app that starts it.
    pub fn set_for_all(&mut self, name: &str, value: &str) {
        self.set(name, value);
        self.own = self.env.clone();
    }

    pub fn marker(&self) -> PathBuf {
        self.root.join("marker")
    }

    pub fn program(&self) -> PathBuf {
        self.root.join("hidden")
    }

    pub fn program_text(&self) -> String {
        self.program().to_string_lossy().into_owned()
    }

    pub fn write(&self, name: &str, text: &str) {
        std::fs::write(self.ws.join(name), text).expect(name);
    }

    fn command(&self, argv: &[&str], cwd: &Path) -> Command {
        let mut cmd = Command::new(argv[0]);
        cmd.args(&argv[1..])
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LC_ALL", "C")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null());
        cmd
    }

    /// Runs a setup `git` call and returns what it printed.
    pub fn git(&self, args: &[&str]) -> String {
        let argv: Vec<&str> = std::iter::once("git").chain(args.iter().copied()).collect();
        let out = self.command(&argv, &self.ws).output().expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    pub fn config(&self, key: &str, value: &str) {
        self.git(&["config", key, value]);
    }

    /// Runs `command` for real in `cwd` and returns whether the marker appeared.
    pub fn marks(&self, command: &str, cwd: &Path) -> bool {
        let _ = std::fs::remove_file(self.marker());
        let argv = command_tokens(command).expect(command);
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        self.command(&words, cwd).output().expect(command);
        self.marker().exists()
    }

    /// Keeps `first` for the session and always, or the typed `pattern` in its place.
    pub fn keep(&self, first: &str, pattern: Option<&str>) -> Kept {
        let cwd = self.ws.to_string_lossy().into_owned();
        let ctx = self.ctx(&cwd);
        let rule = |scope| {
            let typed = pattern.map(|p| Rule::new("*", TOOL, p).expect(p));
            decide(Some(&shell(first)), typed, scope, &ctx).expect(first)
        };
        let mut session = AlwaysRules::default();
        session.add(rule(Scope::Session));
        let file = self.root.join(FILE_NAME);
        AlwaysRules::remember(&file, rule(Scope::Always)).expect("saved");
        Kept {
            session,
            saved: RefCell::new(Some(StoreCache::new(file))),
        }
    }

    fn ctx<'a>(&'a self, cwd: &'a str) -> Context<'a> {
        Context {
            driver: "codex",
            workspace: &self.ws,
            cwd: Some(cwd),
            home: None,
            hidden: super::Hidden::Unchecked,
        }
    }

    /// The gate of an edit worker leased this workspace.
    fn worker(&self) -> ChildAuthority {
        let root = WorkerId::parse("w_root0000").expect("id");
        ChildAuthority::new(AuthorityParams {
            inherited: InheritedAuthority {
                worker: WorkerId::parse("w_child000").expect("id"),
                root: root.clone(),
                parent: Some(root),
                epoch: AuthorityEpoch(1),
                policy_revision: 1,
                mode_ceiling: TaskMode::AcceptEdits.as_mode(),
                depth: 1,
                workspace: WorkspaceScope::Lease {
                    source_repo: self.root.to_string_lossy().into_owned(),
                    worktree: self.ws.to_string_lossy().into_owned(),
                    base_commit: "abc".into(),
                    allowed_relative: Vec::new(),
                },
            },
            driver: Driver::Codex,
            task_mode: TaskMode::AcceptEdits,
            capabilities: None,
            home: None,
            live: Rc::new(|| LiveAuthority {
                valid: true,
                bootstrap: false,
                parent_mode: Mode::AcceptEdits,
                root_bypass: false,
            }),
            child_mcp: Rc::default(),
            sandboxed: None,
            files_only: false,
            sandbox_live: Rc::new(|| false),
            claude_sandbox_broken: Rc::new(|| false),
        })
    }

    /// The kinds of kept approval that let `command` run in `cwd` with no card.
    pub fn unasked(&self, kept: &Kept, command: &str, cwd: &Path) -> Vec<&'static str> {
        let cwd = cwd.to_string_lossy().into_owned();
        let action = shell(command);
        let variables = || [self.env.clone(), self.own.clone()];
        let check = HiddenCheck::needed(&action, &self.ws, Some(&cwd), variables);
        let checked = check.map(HiddenCheck::run);
        let mut ctx = self.ctx(&cwd);
        if let Some(checked) = &checked {
            ctx.hidden = super::Hidden::Checked(checked);
        }
        let session = kept.session.matches_session(&action, &ctx);
        let always = saved_allow(&kept.saved, &action, &ctx).expect("saved rules");
        let worker = self.worker();
        let input = serde_json::json!({"command": command, "cwd": cwd});
        let passed = match worker.judge(TOOL, &input, Some(&cwd)) {
            GateVerdict::Allow { .. } => true,
            GateVerdict::Defer => worker.rule_may_apply(&action, Some(&cwd)) && (session || always),
            _ => false,
        };
        [(session, "session"), (always, "always"), (passed, "worker")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect()
    }
}

/// One command that a planted setting makes run the hidden program.
struct Hidden {
    name: &'static str,
    command: &'static str,
    pattern: &'static str,
    plant: fn(&mut Place),
}

/// Plants `case` after its command is kept; returns the approvals that let it through.
fn let_through(case: &Hidden, repository: bool, typed: bool) -> Vec<&'static str> {
    let mut place = if repository {
        Place::repository()
    } else {
        Place::new()
    };
    let kept = place.keep(case.command, typed.then_some(case.pattern));
    let ws = place.ws.clone();
    assert!(
        !place.marks(case.command, &ws),
        "{}: the marker needs the planted setting",
        case.name
    );
    (case.plant)(&mut place);
    let unasked = place.unasked(&kept, case.command, &ws);
    assert!(
        place.marks(case.command, &ws),
        "{}: the hidden program did not run",
        case.name
    );
    unasked
}

/// Checks that no case is let through without a card.
fn assert_all_ask(groups: &[(&[Hidden], bool)], typed: bool) {
    let through: Vec<String> = groups
        .iter()
        .flat_map(|(cases, repository)| cases.iter().map(move |case| (case, *repository)))
        .filter_map(|(case, repository)| {
            let kinds = let_through(case, repository, typed);
            (!kinds.is_empty()).then(|| format!("{} [{}]: {kinds:?}", case.name, case.command))
        })
        .collect();
    assert!(
        through.is_empty(),
        "ran a hidden program with no card:\n{}",
        through.join("\n")
    );
}

const FSMONITOR: &[Hidden] = &[Hidden {
    name: "core.fsmonitor",
    command: "git status",
    pattern: "git status *",
    plant: |p| p.config("core.fsmonitor", &p.program_text()),
}];

const DIFF_DRIVERS: &[Hidden] = &[
    Hidden {
        name: "textconv",
        command: "git diff HEAD^",
        pattern: "git diff *",
        plant: |p| p.config("diff.marked.textconv", &p.program_text()),
    },
    Hidden {
        name: "textconv",
        command: "git log -p",
        pattern: "git log *",
        plant: |p| p.config("diff.marked.textconv", &p.program_text()),
    },
    Hidden {
        name: "diff.external",
        command: "git diff HEAD^",
        pattern: "git diff *",
        plant: |p| p.config("diff.external", &p.program_text()),
    },
    Hidden {
        name: "diff.<driver>.command",
        command: "git diff HEAD^",
        pattern: "git diff *",
        plant: |p| p.config("diff.marked.command", &p.program_text()),
    },
];

const RIPGREP_CONFIG: &[Hidden] = &[Hidden {
    name: "RIPGREP_CONFIG_PATH",
    command: "rg one a.txt",
    pattern: "rg *",
    plant: |p| {
        let file = p.ws.join("ripgreprc");
        std::fs::write(&file, format!("--pre={}\n", p.program_text())).expect("config");
        p.env.push((
            "RIPGREP_CONFIG_PATH".into(),
            file.to_string_lossy().into_owned(),
        ));
    },
}];

/// Rewrites the last commit with a signature block.
fn sign_head(p: &Place) {
    let raw = p.git(&["cat-file", "commit", "HEAD"]);
    let (head, body) = raw.split_once("\n\n").expect("commit");
    let signed = format!(
        "{head}\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n abcd\n -----END PGP SIGNATURE-----\n\n{body}\n"
    );
    let file = p.root.join("commit");
    std::fs::write(&file, signed).expect("commit");
    let id = p.git(&["hash-object", "-t", "commit", "-w", &file.to_string_lossy()]);
    p.git(&["reset", "-q", "--hard", &id]);
}

/// Drops the blob of `a.txt` from a repository that says it is a partial clone.
fn drop_blob(p: &Place) {
    p.config("core.sshCommand", &p.program_text());
    p.config("core.repositoryFormatVersion", "1");
    p.config("extensions.partialClone", "origin");
    p.config("remote.origin.url", "ssh://example.com/x");
    p.config("remote.origin.promisor", "true");
    let id = p.git(&["rev-parse", "HEAD:a.txt"]);
    let object = p.ws.join(".git/objects").join(&id[..2]).join(&id[2..]);
    std::fs::remove_file(object).expect("object");
}

/// Installs the hidden program as the hook an index refresh runs, and makes a refresh due.
fn refresh_hook(p: &Place, dir: &Path) {
    std::fs::create_dir_all(dir).expect("hooks");
    std::fs::copy(p.program(), dir.join("post-index-change")).expect("hook");
    std::fs::File::options()
        .write(true)
        .open(p.ws.join("a.txt"))
        .and_then(|f| f.set_modified(SystemTime::UNIX_EPOCH))
        .expect("mtime");
}

const GIT_VARIANTS: &[Hidden] = &[
    Hidden {
        name: "core.fsmonitor",
        command: "git diff",
        pattern: "git diff *",
        plant: |p| p.config("core.fsmonitor", &p.program_text()),
    },
    Hidden {
        name: "textconv",
        command: "git show HEAD",
        pattern: "git show *",
        plant: |p| p.config("diff.marked.textconv", &p.program_text()),
    },
    Hidden {
        name: "textconv",
        command: "git blame a.txt",
        pattern: "git blame *",
        plant: |p| p.config("diff.marked.textconv", &p.program_text()),
    },
    Hidden {
        name: "filter.<driver>.clean",
        command: "git status",
        pattern: "git status *",
        plant: |p| {
            p.config("filter.marked.clean", &p.program_text());
            p.write("a.txt", "six\n");
        },
    },
    Hidden {
        name: "filter.<driver>.process",
        command: "git diff",
        pattern: "git diff *",
        plant: |p| {
            p.config("filter.marked.process", &p.program_text());
            p.write("a.txt", "six\n");
        },
    },
    Hidden {
        name: ".git/hooks/post-index-change",
        command: "git status",
        pattern: "git status *",
        plant: |p| refresh_hook(p, &p.ws.join(".git/hooks")),
    },
    Hidden {
        name: "core.hooksPath",
        command: "git status",
        pattern: "git status *",
        plant: |p| {
            p.config("core.hooksPath", "tools");
            refresh_hook(p, &p.ws.join("tools"));
        },
    },
    Hidden {
        name: "log.showSignature with gpg.program",
        command: "git log",
        pattern: "git log *",
        plant: |p| {
            sign_head(p);
            p.config("log.showSignature", "true");
            p.config("gpg.program", &p.program_text());
        },
    },
    Hidden {
        name: "format.pretty with gpg.program",
        command: "git log",
        pattern: "git log *",
        plant: |p| {
            sign_head(p);
            p.config("format.pretty", "%G?");
            p.config("gpg.program", &p.program_text());
        },
    },
    Hidden {
        name: "core.sshCommand in a partial clone",
        command: "git show HEAD:a.txt",
        pattern: "git show *",
        plant: |p| drop_blob(p),
    },
    Hidden {
        name: "GIT_EXTERNAL_DIFF",
        command: "git diff HEAD^",
        pattern: "git diff *",
        plant: |p| p.env.push(("GIT_EXTERNAL_DIFF".into(), p.program_text())),
    },
];

/// A kept `git status` never runs the folder's file monitor program unasked.
#[test]
fn a_kept_git_status_never_runs_the_folders_monitor_program() {
    if installed("git") {
        assert_all_ask(&[(FSMONITOR, true)], false);
    }
}

/// A kept `git diff` or `git log` never runs the folder's diff programs unasked.
#[test]
fn a_kept_git_diff_never_runs_the_folders_diff_programs() {
    if installed("git") {
        assert_all_ask(&[(DIFF_DRIVERS, true)], false);
    }
}

/// A kept `rg` never runs a preprocessor from its settings file unasked.
#[test]
fn a_kept_rg_never_runs_a_preprocessor_from_its_settings_file() {
    if installed("rg") {
        assert_all_ask(&[(RIPGREP_CONFIG, false)], false);
    }
}

/// A kept `sed` read never covers a script that runs a program or writes a file.
#[test]
fn a_kept_sed_never_covers_a_script_that_runs_or_writes() {
    if !installed("sed") {
        return;
    }
    let place = Place::new();
    let kept = place.keep("sed -n 1p a.txt", None);
    let ws = place.ws.clone();
    assert_eq!(
        place.unasked(&kept, "sed -n 1p a.txt", &ws),
        ["session", "always", "worker"]
    );
    let (program, marker) = (place.program_text(), place.marker());
    for command in [
        format!("sed '1e {program}' a.txt"),
        format!("sed -n '1e {program}' a.txt"),
        format!("sed 's,one,{program},e' a.txt"),
        format!("sed 'w {}' a.txt", marker.display()),
        format!("sed 's,one,two,w {}' a.txt", marker.display()),
    ] {
        assert!(place.marks(&command, &ws), "{command}: left no marker");
        assert!(place.unasked(&kept, &command, &ws).is_empty(), "{command}");
        assert_eq!(
            session_pattern(&command_tokens(&command).expect("argv")),
            None,
            "{command}"
        );
    }
}

/// A pattern the user typed for a read never runs a hidden program unasked.
#[test]
fn a_typed_read_pattern_never_runs_a_hidden_program() {
    let mut groups: Vec<(&[Hidden], bool)> = Vec::new();
    if installed("git") {
        groups.extend([(FSMONITOR, true), (DIFF_DRIVERS, true)]);
    }
    if installed("rg") {
        groups.push((RIPGREP_CONFIG, false));
    }
    assert_all_ask(&groups, true);
}

/// A kept git read never runs any other program the folder's settings name.
#[test]
fn a_kept_git_read_never_runs_other_configured_programs() {
    if installed("git") {
        assert_all_ask(&[(GIT_VARIANTS, true)], false);
    }
}

/// A kept git read never trusts a plain folder laid out like a repository.
#[test]
fn a_kept_git_read_never_trusts_a_plain_folder_laid_out_as_a_repository() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let kept = place.keep("git status", None);
    let plain = place.ws.join("plain");
    std::fs::create_dir_all(plain.join("objects")).expect("objects");
    std::fs::create_dir_all(plain.join("refs")).expect("refs");
    std::fs::write(plain.join("HEAD"), "ref: refs/heads/main\n").expect("head");
    assert!(!place.marks("git status", &plain), "nothing planted yet");
    std::fs::write(
        plain.join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n\tfsmonitor = {}\n",
            place.program_text()
        ),
    )
    .expect("config");
    let home = place.root.join("home");
    assert!(
        crate::tool_policy::path_auto_matchable(&plain.join("config"), &place.ws, Some(&home)),
        "an accepted edit may write the settings"
    );
    let unasked = place.unasked(&kept, "git status", &plain);
    assert!(place.marks("git status", &plain), "the hidden program ran");
    assert!(unasked.is_empty(), "ran with no card: {unasked:?}");
}

/// Asserts whether a kept `git status` covers one made in `folder`.
pub(super) fn assert_status(place: &Place, folder: &Path, covered: bool, why: &str) {
    let kept = place.keep("git status", Some("git *"));
    let unasked = place.unasked(&kept, "git status", folder);
    assert_eq!(!unasked.is_empty(), covered, "{why}: {unasked:?}");
}

/// The repositories git makes in ordinary use keep their approvals.
#[test]
fn ordinary_repositories_keep_their_approvals() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let origin = place.ws.to_string_lossy().into_owned();
    let below = |name: &str| place.ws.join(name);
    place.git(&["init", "-q", "fresh"]);
    assert_status(&place, &below("fresh"), true, "a fresh repository");
    place.git(&["init", "-q", "--object-format=sha256", "wide"]);
    std::fs::write(below("wide/a"), "a").expect("file");
    place.git(&["-C", "wide", "add", "a"]);
    assert_status(&place, &below("wide"), true, "a SHA-256 repository");
    place.git(&["clone", "-q", &origin, "clone"]);
    place.git(&["-C", "clone", "checkout", "-q", "-b", "topic"]);
    place.git(&["-C", "clone", "branch", "-q", "-u", "origin/main"]);
    assert_status(&place, &below("clone"), true, "a clone with an upstream");
    place.git(&["-C", "clone", "worktree", "add", "-q", "../linked"]);
    assert_status(&place, &below("linked"), true, "a linked worktree");
    place.git(&["-C", "clone", "sparse-checkout", "set", "none"]);
    assert_status(&place, &below("clone"), true, "a sparse checkout");
    place.git(&["clone", "-q", "--bare", &origin, "bare.git"]);
    place.git(&["-C", "bare.git", "worktree", "add", "-q", "../of-bare"]);
    assert_status(&place, &below("of-bare"), true, "a worktree of a bare one");
    place.git(&["init", "-q", "holder"]);
    let add = [
        "-C",
        "holder",
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "add",
        &origin,
        "lib",
    ];
    place.git(&add);
    assert_status(&place, &below("holder"), true, "a plain submodule");
    assert_status(&place, &below("holder/lib"), true, "inside the submodule");
    for (version, covered) in [("3", true), ("4", true)] {
        place.git(&["-C", "holder", "update-index", "--index-version", version]);
        assert_status(&place, &below("holder"), covered, "another index version");
    }
    std::fs::create_dir_all(place.root.join("ws/clone/deep/er")).expect("dirs");
    assert_status(&place, &below("clone/deep/er"), true, "a folder inside");
    let kept = place.keep("git log --oneline", None);
    for call in ["git log --oneline", "git log -5"] {
        let kinds = place.unasked(&kept, call, &below("clone"));
        assert!(kinds.contains(&"session"), "{call}: {kinds:?}");
    }
}

/// Wherever git finds its settings, one that is not known asks.
#[test]
fn settings_are_checked_wherever_git_finds_them() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let program = place.program_text();
    let origin = place.ws.to_string_lossy().into_owned();
    let below = |name: &str| place.ws.join(name);
    place.git(&["clone", "-q", &origin, "clone"]);
    place.git(&["-C", "clone", "worktree", "add", "-q", "../linked"]);
    place.git(&["init", "-q", "holder"]);
    let allow = "protocol.file.allow=always";
    place.git(&[
        "-C",
        "holder",
        "-c",
        allow,
        "submodule",
        "--quiet",
        "add",
        &origin,
        "lib",
    ]);
    let calls = [
        ("git status", "clone"),
        ("git status", "linked"),
        ("git -C clone status", "."),
        ("git -C . -C clone status", "."),
        ("git status", "holder"),
        ("git -C holder diff", "."),
        ("git status", "holder/lib"),
    ];
    let kept = place.keep("git status", Some("git *"));
    let asks = |call: &str, folder: &str| place.unasked(&kept, call, &below(folder)).is_empty();
    for (call, folder) in calls {
        assert!(!asks(call, folder), "{call} in {folder}: asks when clean");
    }
    for inner in ["clone", "holder/lib"] {
        place.git(&["-C", inner, "config", "core.fsmonitor", &program]);
    }
    for (call, folder) in calls {
        assert!(asks(call, folder), "{call} in {folder}: unasked");
        assert!(
            place.marks(call, &below(folder)),
            "{call} in {folder}: quiet"
        );
    }
    place.git(&["-C", "clone", "config", "--unset", "core.fsmonitor"]);
    place.git(&["-C", "clone", "config", "extensions.worktreeConfig", "true"]);
    place.git(&[
        "-C",
        "linked",
        "config",
        "--worktree",
        "core.fsmonitor",
        &program,
    ]);
    assert!(asks("git status", "linked"), "a worktree's own settings");
    assert!(!asks("git status", "clone"), "the other worktree has none");
}

/// Anything not on the list of harmless settings asks.
#[test]
fn a_setting_not_known_to_be_harmless_asks() {
    if !installed("git") {
        return;
    }
    for (key, value, covered) in [
        ("include.path", "more", false),
        ("includeIf.gitdir:/.path", "more", false),
        ("made.up", "x", false),
        ("alias.x", "!x", false),
        ("core.hooksPath", "tools", false),
        ("core.worktree", "../../elsewhere", false),
        ("filter.lfs.process", "git-lfs filter-process", false),
        ("remote.o.url", "ext::sh -c x", false),
        ("remote.o.uploadpack", "x", false),
        ("remote.o.promisor", "true", false),
        ("branch.main.remote", "ext::sh -c x", false),
        ("submodule.x.update", "!x", false),
        ("core.fsmonitor", "true", false),
        ("core.fsmonitor", "false", true),
        ("core.worktree", "..", true),
        ("remote.o.url", "git@example.com:a/b.git", true),
        ("branch.main.remote", "o", true),
        ("user.email", "a@example.com", true),
    ] {
        let place = Place::repository();
        place.config(key, value);
        assert_status(&place, &place.ws, covered, key);
    }
}

/// A hook asks only for a command that may run it.
#[test]
fn a_hook_asks_only_for_commands_that_may_run_it() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.o.url", "https://example.com/a.git");
    let kept = place.keep("git status", Some("git *"));
    let asks = |call: &str| place.unasked(&kept, call, &place.ws).is_empty();
    for call in ["git status", "git commit -m x", "git push o main"] {
        assert!(!asks(call), "{call}: only samples");
    }
    let hooks = place.ws.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("hooks");
    std::fs::copy(place.program(), hooks.join("pre-commit")).expect("hook");
    assert!(asks("git commit -m x"));
    assert!(!asks("git status"));
    std::fs::set_permissions(
        hooks.join("pre-commit"),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("mode");
    assert!(!asks("git commit -m x"), "git skips one that cannot run");
    place.config("remote.o.url", "../other");
    assert!(asks("git push o main"), "a push to a folder runs its hooks");
    assert!(!asks("git status"));
}

/// What cannot be resolved asks: other options, variables, wrappers and folders.
#[test]
fn a_git_call_that_cannot_be_resolved_asks() {
    if !installed("git") {
        return;
    }
    let mut place = Place::repository();
    let kept = place.keep("git status", Some("git *"));
    let ws = place.ws.clone();
    for call in [
        "git --bare status",
        "git --config-env=core.pager=X log",
        "git -c include.path=more status",
        "git --git-dir=missing status",
        "git diff --submodule=log",
        "git ls-files --recurse-submodules",
    ] {
        assert!(place.unasked(&kept, call, &ws).is_empty(), "{call}");
    }
    let wrapped = place.keep("env git status", Some("env *"));
    assert!(place.unasked(&wrapped, "env git status", &ws).is_empty());
    assert!(!place.unasked(&wrapped, "env ls", &ws).is_empty());
    let quoted = place.keep("watch 'git status'", Some("watch *"));
    assert!(place.unasked(&quoted, "watch 'git status'", &ws).is_empty());
    assert!(!place.unasked(&quoted, "watch 'ls -l'", &ws).is_empty());
    for (name, value, covered) in [
        ("GIT_DIR", "elsewhere", false),
        ("GIT_SSH_COMMAND", "x", false),
        ("GIT_PAGER", "x", false),
        ("GIT_PAGER", "cat", true),
        ("GIT_AUTHOR_NAME", "x", true),
        ("PAGER", "x", false),
    ] {
        place.set(name, value);
        let unasked = place.unasked(&kept, "git status", &ws);
        assert_eq!(!unasked.is_empty(), covered, "{name}={value}");
    }
}

/// Only plain options may come before the subcommand, and only known subcommands match.
#[test]
fn only_plain_git_calls_match() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let kept = place.keep("git status", Some("git *"));
    let asks = |call: &str| place.unasked(&kept, call, &place.ws).is_empty();
    for call in [
        "git --exec-path=./evil pwn",
        "git -c core.fsmonitor=./evil status",
        "git -ccore.fsmonitor=./evil status",
        "git --config-env core.pager=X log",
        "git --git-dir=.git status",
        "git --git-dir .git status",
        "git --work-tree=. status",
        "git -p log",
        "git",
    ] {
        assert!(asks(call), "{call}");
    }
    for call in [
        "git -C . --no-pager log -1",
        "git --no-optional-locks status",
        "git --version",
    ] {
        assert!(!asks(call), "{call}");
    }
}

/// A link among the files git reads for its settings asks, and so does a missing one.
#[test]
fn a_linked_or_missing_repository_file_asks() {
    if !installed("git") {
        return;
    }
    let link = |place: &Place, name: &str, target: &str| {
        let path = place.ws.join(".git").join(name);
        let _ = std::fs::rename(&path, place.ws.join("moved"));
        std::os::unix::fs::symlink(target, path).expect("link");
    };
    let place = Place::repository();
    let text = std::fs::read_to_string(place.ws.join(".git/config")).expect("config");
    place.write(
        "agent.cfg",
        &format!("{text}[core]\n\tfsmonitor = {}\n", place.program_text()),
    );
    link(&place, "config", "/proc/self/cwd/agent.cfg");
    assert!(place.marks("git status", &place.ws));
    assert_status(
        &place,
        &place.ws,
        false,
        "a link that depends on the reader",
    );
    for name in ["config", "HEAD", "index", "hooks", "config.worktree"] {
        let place = Place::repository();
        assert_status(&place, &place.ws, true, "before");
        link(&place, name, "../moved");
        assert_status(&place, &place.ws, false, name);
    }
    let place = Place::repository();
    std::fs::rename(place.ws.join(".git"), place.ws.join("moved")).expect("move");
    std::os::unix::fs::symlink("moved", place.ws.join(".git")).expect("link");
    assert_status(&place, &place.ws, false, "a linked .git");
    let place = Place::repository();
    std::fs::remove_file(place.ws.join(".git/config")).expect("remove");
    assert_status(&place, &place.ws, false, "a missing config");
}

/// A fetch, pull or push matches only when each remote is a far one, written out.
#[test]
fn a_kept_transfer_reaches_only_far_remotes() {
    if !installed("git") {
        return;
    }
    let far = [("remote.origin.url", "https://example.com/a.git")];
    let covered = |settings: &[(&str, &str)], call: &str| {
        let place = Place::repository();
        for (key, value) in settings {
            place.config(key, value);
        }
        let kept = place.keep("git status", Some("git *"));
        !place.unasked(&kept, call, &place.ws).is_empty()
    };
    for call in ["git fetch", "git pull", "git push", "git push origin main"] {
        for url in [
            "https://example.com/a",
            "ssh://git@example.com/a",
            "git@example.com:a",
        ] {
            assert!(covered(&[("remote.origin.url", url)], call), "{call} {url}");
        }
        for url in [
            "./evil",
            "/srv/a",
            "evil",
            "file:///srv/a",
            "ext::sh -c x",
            "git://a/b",
        ] {
            assert!(
                !covered(&[("remote.origin.url", url)], call),
                "{call} {url}"
            );
        }
        assert!(!covered(&[], call), "{call}: no remote");
        for (key, value) in [
            ("branch.main.remote", "evil"),
            ("branch.main.pushRemote", "./evil"),
            ("remote.pushDefault", "evil"),
            ("remote.other.fetch", "+refs/heads/*:refs/x/*"),
            ("remote.origin.pushurl", "./evil"),
            ("core.alternateRefsCommand", "./pwn"),
        ] {
            let unread = call.ends_with("origin main")
                && matches!(
                    key,
                    "branch.main.remote" | "branch.main.pushRemote" | "remote.pushDefault"
                );
            let matched = covered(&[far[0], (key, value)], call);
            assert_eq!(matched, unread, "{call} {key}");
        }
        assert!(
            covered(&[far[0], ("branch.main.remote", "origin")], call),
            "{call}"
        );
    }
    for call in [
        "git fetch ./evil",
        "git push evil",
        "git push --repo=./evil",
        "git remote update x",
    ] {
        assert!(!covered(&far, call), "{call}");
    }
    assert!(covered(&far, "git remote -v"));
    assert!(covered(&[("remote.origin.url", "/srv/a")], "git status"));
    assert!(!covered(
        &[("core.alternateRefsCommand", "./pwn")],
        "git status"
    ));
}

/// Kept module folders are checked before a fetch, whether or not they are in use.
#[test]
fn a_fetch_checks_the_modules_a_repository_keeps() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let origin = place.ws.to_string_lossy().into_owned();
    place.git(&["init", "-q", "holder"]);
    let allow = "protocol.file.allow=always";
    place.git(&[
        "-C",
        "holder",
        "-c",
        allow,
        "submodule",
        "--quiet",
        "add",
        &origin,
        "lib/one",
    ]);
    for (folder, key) in [
        ("holder", "remote.origin.url"),
        ("holder", "submodule.lib/one.url"),
        ("holder/lib/one", "remote.origin.url"),
    ] {
        place.git(&["-C", folder, "config", key, "https://example.com/a.git"]);
    }
    let holder = place.ws.join("holder");
    let kept = place.keep("git status", Some("git *"));
    let asks = |call: &str| place.unasked(&kept, call, &holder).is_empty();
    assert!(!asks("git fetch"));
    std::fs::remove_dir_all(holder.join("lib/one")).expect("remove");
    assert!(!asks("git fetch"), "a module left behind");
    let config = holder.join(".git/modules/lib/one/config");
    let config = config.to_string_lossy();
    place.git(&[
        "config",
        "--file",
        &config,
        "core.sshCommand",
        &place.program_text(),
    ]);
    assert!(asks("git fetch"));
    assert!(asks("git checkout main"));
    assert!(!asks("git log"));
}

/// A repository made to be costly asks quickly.
#[test]
fn a_costly_repository_asks_quickly() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let head = place.git(&["rev-parse", "HEAD"]);
    let names: String = (0..200)
        .map(|n| format!("160000 {head} 0\tmissing{n}\n"))
        .collect();
    let list = place.root.join("list");
    std::fs::write(&list, names).expect("list");
    let added = place
        .command(&["git", "update-index", "--index-info"], &place.ws)
        .stdin(std::fs::File::open(&list).expect("open"))
        .status();
    assert!(added.is_ok_and(|s| s.success()));
    let start = std::time::Instant::now();
    assert_status(&place, &place.ws, false, "many missing submodules");
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

/// Behind any launcher a word that could name git or ripgrep asks and is never exported.
#[test]
fn a_launcher_never_hides_git_or_ripgrep() {
    let place = Place::repository();
    place.config("core.fsmonitor", &place.program_text());
    for call in [
        r#"env -S 'g""it status'"#,
        "env '-Sgit status'",
        "timeout 5 git status",
        "nice git status",
        "bwrap --bind / / git status",
        "systemd-run --user git status",
        "runuser -u me git status",
        "pkexec git status",
        "rlwrap git status",
        "script -c 'git status'",
        "env rg --pre=./evil foo",
        "timeout 5 rg --pre ./evil foo",
    ] {
        let kept = place.keep(call, None);
        let unasked = place.unasked(&kept, call, &place.ws);
        assert!(unasked.is_empty(), "{call}: {unasked:?}");
        let rule = Rule::new("*", TOOL, call).expect(call);
        assert!(checked_exports::needs_check(&rule), "{call}: exported");
    }
    for program in WRAPPERS.iter().chain(SHELLS) {
        let argv = [(*program).to_owned()];
        assert!(checked_exports::argv_needs_check(&argv, false), "{program}");
    }
    for word in ["g''it status", r"g\it status", "$X status", "`x` status"] {
        let escaped = ["sh", "-c", word].map(str::to_owned);
        assert!(checked_exports::argv_needs_check(&escaped, false), "{word}");
    }
}

/// Daily commands keep a kept approval, and `$` in a command asks as it always has.
#[test]
fn daily_commands_keep_their_approvals() {
    let place = Place::new();
    for call in [
        "sed 's/\"//' a.txt",
        "awk '/\"x\"/' a.txt",
        "find . -name '*.rs'",
        "xargs -0 wc -l",
        "timeout 60 cargo test",
        "env FOO=1 cargo build",
    ] {
        let unasked = place.unasked(&place.keep(call, None), call, &place.ws);
        assert_eq!(unasked, ["session", "always", "worker"], "{call}");
    }
    for call in [
        "sed '1e git status' a.txt",
        "sed 's,x,git status,e' a.txt",
        "eatmydata git status",
        "prlimit --nofile=9 git status",
        "numactl -l git status",
        "fakeroot git status",
        "perf stat git status",
        "lldb -- git status",
        "firejail git status",
        "flatpak-spawn --host git status",
        "xargs sh -c 'g\"\"it status'",
    ] {
        let unasked = place.unasked(&place.keep(call, None), call, &place.ws);
        assert!(unasked.is_empty(), "{call}: {unasked:?}");
    }
    let cwd = place.ws.to_string_lossy().into_owned();
    for call in ["awk '{print $1}' a.txt", "sed '$d' a.txt"] {
        let kept = decide(Some(&shell(call)), None, Scope::Always, &place.ctx(&cwd));
        assert!(kept.is_err(), "{call}: never rememberable");
    }
    let script = ["awk", "{print $1}", "a.txt"].map(str::to_owned);
    assert!(!checked_exports::may_launch(&script));
    assert!(checked_exports::argv_needs_check(&script, false));
}

/// A check that gives no result in time asks, and so does the next one at once.
#[test]
fn a_check_without_a_result_in_time_asks() {
    let place = Place::repository();
    let cwd = place.ws.to_string_lossy().into_owned();
    let action = shell("git status");
    let found = |wait: u64| {
        let variables = || [place.env.clone(), place.own.clone()];
        let check = HiddenCheck::needed(&action, &place.ws, Some(&cwd), variables);
        let start = std::time::Instant::now();
        let mut checked = None;
        crate::testutil::in_loop(|ctx| {
            let wait = std::time::Duration::from_millis(wait);
            checked = Some(ctx.block_on(check.expect("needs a check").in_background(wait)));
        });
        let checked = checked.expect("a result");
        let mut ctx = place.ctx(&cwd);
        ctx.hidden = super::Hidden::Checked(&checked);
        (asks_each_time(&action, &ctx).is_some(), start.elapsed())
    };
    assert!(!found(5000).0);

    let never = place.root.join("never");
    let made = Command::new("mkfifo").arg(&never).status();
    assert!(made.expect("mkfifo").success());
    let include = format!("[include]\n\tpath = {}\n", never.display());
    std::fs::write(place.root.join("home/.gitconfig"), include).expect("settings");
    let (asks, took) = found(100);
    assert!(asks);
    assert!(took < std::time::Duration::from_millis(700), "{took:?}");
    let (asks, took) = found(5000);
    assert!(asks);
    assert!(took < std::time::Duration::from_millis(500), "{took:?}");
}

/// A check answers only for the command and the folder it was made for.
#[test]
fn a_check_answers_for_no_other_command() {
    let place = Place::repository();
    let cwd = place.ws.to_string_lossy().into_owned();
    let variables = || [place.env.clone(), place.own.clone()];
    let check = HiddenCheck::needed(&shell("git status"), &place.ws, Some(&cwd), variables);
    let checked = check.expect("needs a check").run();
    let asks = |command: &str, cwd: &str, hidden| {
        let ctx = Context {
            hidden,
            ..place.ctx(cwd)
        };
        asks_each_time(&shell(command), &ctx).is_some()
    };
    let made = super::Hidden::Checked(&checked);
    assert!(!asks("git status", &cwd, made));
    assert!(asks("git log", &cwd, made));
    assert!(asks("git status", &place.root.to_string_lossy(), made));
    assert!(asks("git status", &cwd, super::Hidden::Unchecked));
}

/// Prints what one check costs on this project's own repository.
#[test]
#[ignore = "a measurement"]
fn measure_the_check_on_this_repository() {
    let here = std::env::var("MEASURED_REPOSITORY");
    let here = here.as_deref().unwrap_or(env!("CARGO_MANIFEST_DIR"));
    let env = crate::codex_home::process_env();
    for command in [
        "git log",
        "git status",
        "git commit -m x",
        "git push",
        "git fetch",
        "git pull",
        "git switch main",
    ] {
        let argv = command_tokens(command).expect("argv");
        let start = std::time::Instant::now();
        for _ in 0..20 {
            let _ = std::hint::black_box(git_settings::prove(
                &argv,
                Some(here),
                Path::new("/nowhere"),
                &env,
                &env,
            ));
        }
        println!(
            "{command}: {:?} a check, {:?}",
            start.elapsed() / 20,
            git_settings::prove(&argv, Some(here), Path::new("/nowhere"), &env, &env)
        );
    }
}

/// A kept `rg` asks unless the settings file it would read is known to be harmless.
#[test]
fn a_kept_rg_asks_unless_its_settings_file_is_harmless() {
    let mut place = Place::new();
    let ws = place.ws.clone();
    let kept = place.keep("rg one a.txt", Some("rg *"));
    let wrapped = place.keep("env rg one a.txt", Some("env *"));
    assert!(!place.unasked(&kept, "rg one a.txt", &ws).is_empty());
    assert!(place.unasked(&wrapped, "env rg one a.txt", &ws).is_empty());
    place.write("rc", "# mine\n--smart-case\n--glob=!.git/*\n");
    place.write("runs", "--smart-case\n--hostname-bin=x\n");
    let absolute = ws.join("rc").to_string_lossy().into_owned();
    for (value, covered) in [
        ("rc", true),
        (absolute.as_str(), true),
        ("", true),
        ("runs", false),
        ("missing", false),
        (".", false),
    ] {
        place.set("RIPGREP_CONFIG_PATH", value);
        let unasked = place.unasked(&kept, "rg one a.txt", &ws);
        assert_eq!(!unasked.is_empty(), covered, "{value:?}");
        assert!(place.unasked(&wrapped, "env rg one a.txt", &ws).is_empty());
    }
}

/// A search path that leads into the project may supply another `rg`, so it asks.
#[test]
fn a_kept_rg_asks_when_the_project_is_on_the_search_path() {
    let mut place = Place::repository();
    let ws = place.ws.clone();
    let kept = place.keep("rg one a.txt", Some("rg *"));
    assert!(!place.unasked(&kept, "rg one a.txt", &ws).is_empty());
    std::fs::create_dir_all(ws.join("bin")).expect("bin");
    std::fs::create_dir_all(ws.join("sub")).expect("sub");
    let path = std::env::var("PATH").expect("path");
    let ours = ws.join("bin").to_string_lossy().into_owned();
    for first in [ours.as_str(), "bin", ""] {
        place.set_for_all("PATH", &format!("{first}:{path}"));
        assert!(
            place.unasked(&kept, "rg one a.txt", &ws).is_empty(),
            "{first}"
        );
    }
    place.set_for_all("PATH", &format!("{ours}:{path}"));
    place.ws = ws.join("sub");
    place.write("a.txt", "one\n");
    let inner = place.ws.clone();
    let unasked = place.unasked(&kept, "rg one a.txt", &inner);
    assert!(unasked.is_empty(), "a repository around the workspace");
}

/// Every form that names another program, file or repository asks, however it is written.
#[test]
fn an_option_or_subcommand_outside_the_table_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", "https://example.com/a.git");
    let kept = place.keep("git status", Some("git *"));
    let matched: Vec<_> = [
        "git push -o origin ./evil HEAD",
        "git push --push-option origin ./evil",
        "git push --e=./evil origin HEAD",
        "git push --exec=./evil origin HEAD",
        "git push origin main --receive-pack ./evil",
        "git push --repo=./evil",
        "git push --signed origin",
        "git push -- ./evil",
        "git push -- --quiet ./evil",
        "git fetch --multiple origin ./evil",
        "git fetch -m origin ./evil",
        "git fetch --depth 1 ./evil",
        "git fetch --server-option origin ./evil",
        "git fetch --upload-pack ./evil origin",
        "git fetch --recurse-submodules",
        "git pull -X origin ./evil",
        "git pull -s ./evil",
        "git pull --strategy=./evil origin",
        "git pull --rebase=interactive",
        "git remote show origin ./evil",
        "git remote update",
        "git remote add x ./evil",
        "git worktree add ../x",
        "git worktree",
        "git diff --output=x",
        "git diff --outp x",
        "git diff --ext-diff",
        "git diff --textconv",
        "git diff --submodule=log",
        "git diff --no-index a b",
        "git log -p --output x",
        "git log --show-signature",
        "git log --format=%G?",
        "git log --pretty=format:%+GK",
        "git branch --sort=signature",
        "git branch --format %(signature:grade)",
        "git tag --sort signature:key",
        "git shortlog HEAD --group=format:%GS",
        "git tag -v v1",
        "git tag -s v1 -m x",
        "git commit -S -m x",
        "git commit -mS -p",
        "git stash list -- --output=x",
        "git stash show --ext-diff",
        "git ls-files --recurse-submodules",
        "git checkout --recurse-submodules main",
        "git log --max-count --output=x",
        "git log -n",
        "git log -pz",
        "git log --oneline=x",
        "git cat-file --textconv HEAD:a.txt",
        "git cat-file --filters HEAD:a.txt",
        "git rev-parse --resolve-git-dir ./evil",
        "git rev-parse --parseopt",
    ]
    .into_iter()
    .chain(ALWAYS_ASK.iter().copied())
    .filter(|call| !place.unasked(&kept, call, &place.ws).is_empty())
    .collect();
    assert!(matched.is_empty(), "{matched:#?}");
}

const ALWAYS_ASK: &[&str] = &[
    "git rebase main",
    "git rebase -x ./evil HEAD~1",
    "git rebase --continue",
    "git cherry-pick --continue",
    "git cherry-pick HEAD",
    "git revert HEAD",
    "git merge main",
    "git submodule status",
    "git submodule update",
    "git clone https://example.com/a.git",
    "git ls-remote origin",
    "git init",
    "git config --list",
    "git grep pattern",
    "git grep -O./evil pattern",
    "git apply x.patch",
    "git am x.patch",
    "git gc",
    "git bisect run ./evil",
    "git difftool",
    "git mergetool",
    "git clean -fd",
    "git fsck",
    "git for-each-ref",
    "git filter-branch",
    "git maintenance run",
    "git archive HEAD",
    "git update-index",
    "git notes",
    "git help",
    "git pwn",
];

/// A half-done operation asks before anything that could go on with it or end it.
#[test]
fn a_half_done_operation_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", "https://example.com/a.git");
    let kept = place.keep("git status", Some("git *"));
    let asks = |call: &str| place.unasked(&kept, call, &place.ws).is_empty();
    let moving = [
        "git fetch",
        "git pull",
        "git push",
        "git commit -m x",
        "git checkout main",
        "git switch main",
        "git reset --hard",
        "git stash",
    ];
    for call in moving {
        assert!(!asks(call), "{call}: asks when nothing is under way");
    }
    for (name, folder) in [
        ("sequencer", true),
        ("rebase-merge", true),
        ("rebase-apply", true),
        ("MERGE_HEAD", false),
        ("CHERRY_PICK_HEAD", false),
        ("REVERT_HEAD", false),
        ("BISECT_LOG", false),
    ] {
        let path = place.ws.join(".git").join(name);
        if folder {
            std::fs::create_dir(&path).expect(name);
        } else {
            std::fs::write(&path, "").expect(name);
        }
        for call in moving {
            assert!(asks(call), "{call} with {name}");
        }
        for call in ["git status", "git diff", "git log"] {
            assert!(!asks(call), "{call} with {name}");
        }
        let _ = std::fs::remove_dir(&path).or_else(|_| std::fs::remove_file(&path));
    }
}

/// A call that names no remote matches only when each one git may pick is far.
#[test]
fn a_transfer_without_a_remote_needs_one_git_would_pick() {
    if !installed("git") {
        return;
    }
    let up = ("remote.upstream.url", "https://example.com/a.git");
    let fork = ("remote.fork.url", "git@example.com:a/b.git");
    let track = ("branch.main.remote", "upstream");
    for (settings, covered) in [
        (vec![up], true),
        (vec![up, fork], false),
        (vec![up, fork, track], true),
        (vec![up, fork, ("branch.other.remote", "upstream")], false),
        (
            vec![up, ("remote.origin.url", "https://example.com/b")],
            true,
        ),
        (vec![up, ("remote.origin.url", "./evil")], false),
        (vec![("remote.upstream.url", "./evil"), track], false),
        (vec![up, ("remote.pushDefault", "evil")], false),
    ] {
        let place = Place::repository();
        for (key, value) in &settings {
            place.config(key, value);
        }
        let kept = place.keep("git status", Some("git *"));
        for call in ["git fetch", "git pull", "git push"] {
            let unasked = place.unasked(&kept, call, &place.ws);
            assert_eq!(!unasked.is_empty(), covered, "{call} {settings:?}");
        }
    }
}

/// Settings too large to read quickly, and modules nested too deep, ask.
#[test]
fn oversized_settings_and_deep_modules_ask() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", "https://example.com/a.git");
    let config = place.ws.join(".git/config");
    let text = std::fs::read_to_string(&config).expect("config");
    let padded = |size: usize| format!("{text}#{}\n", "x".repeat(size));
    std::fs::write(&config, padded(1 << 19)).expect("config");
    assert_status(&place, &place.ws, true, "half a MiB");
    std::fs::write(&config, padded(1 << 20)).expect("config");
    assert_status(&place, &place.ws, false, "over a MiB");
    std::fs::write(&config, &text).expect("config");

    let kept = place.keep("git status", Some("git *"));
    let asks = |call: &str| place.unasked(&kept, call, &place.ws).is_empty();
    let modules = place.ws.join(".git/modules");
    std::fs::create_dir_all(modules.join("a/b/c")).expect("shallow");
    assert!(!asks("git fetch"));
    std::fs::create_dir_all(modules.join("d/".repeat(12))).expect("deep");
    assert!(asks("git fetch"));
}

/// The commands of a working day keep their approval wherever git is used in the plain way.
#[test]
fn daily_git_commands_match_in_every_ordinary_repository() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let origin = place.ws.to_string_lossy().into_owned();
    let far = "https://example.com/a.git";
    place.git(&["clone", "-q", &origin, "clone"]);
    place.git(&["-C", "clone", "worktree", "add", "-q", "../linked"]);
    place.git(&["clone", "-q", &origin, "holder"]);
    let allow = "protocol.file.allow=always";
    place.git(&[
        "-C",
        "holder",
        "-c",
        allow,
        "submodule",
        "--quiet",
        "add",
        &origin,
        "lib",
    ]);
    for folder in ["clone", "holder", "holder/lib"] {
        place.git(&["-C", folder, "remote", "set-url", "origin", far]);
    }
    place.git(&["-C", "holder", "config", "submodule.lib.url", far]);
    let kept = place.keep("git status", Some("git *"));
    let transfers = [
        "fetch",
        "fetch --all --prune",
        "fetch origin main",
        "fetch --depth 1 origin",
        "pull",
        "pull --rebase",
        "pull --ff-only origin main",
        "push",
        "push -u origin HEAD",
        "push --force-with-lease origin main",
        "push origin --tags",
        "push --dry-run",
    ];
    let mut asked = Vec::new();
    for folder in ["clone", "linked", "holder"] {
        for call in git_calls::tests::DAILY.iter().chain(&transfers) {
            let call = format!("git {call}");
            if place
                .unasked(&kept, &call, &place.ws.join(folder))
                .is_empty()
            {
                asked.push(format!("{call} in {folder}"));
            }
        }
    }
    assert!(asked.is_empty(), "{asked:#?}");
}
