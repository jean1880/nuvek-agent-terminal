use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use super::git_probe::Setting;
use super::git_settings::{starts_far, trusted_file, Proof, Unproved, UNTRUSTED_GIT};
use super::{basename, launches, simple_command_tokens, user_keys, RUNNERS};

pub(super) type Variables = [(String, String)];

const ODD_PATH: Unproved = Unproved("a search path that is not plain");
const OTHER_VARIABLE: Unproved = Unproved("a variable that differs from the app's own");
const OWN_PROGRAM: Unproved = Unproved("a program the project supplies");

const COMPARED: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_CONFIG_DIRS",
    "PATH",
    "PAGER",
    "EDITOR",
    "VISUAL",
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "LESS",
    "LESSOPEN",
    "LESSCLOSE",
    "LESSKEY",
    "LESSKEYIN",
    "LESSKEY_CONTENT",
    "LESSKEY_SYSTEM",
    "GNUPGHOME",
    "SHELL",
    "SHELLOPTS",
    "BASHOPTS",
    "ENV",
    "BASH_ENV",
    "ZDOTDIR",
    "OPENSSL_CONF",
    "OPENSSL_MODULES",
    "OPENSSL_ENGINES",
    "GCONV_PATH",
    "LOCPATH",
    "CURL_HOME",
    "NODE_OPTIONS",
];

const COMPARED_STARTS: &[&str] = &["LD_", "DYLD_", "GLIBC_", "BASH_FUNC_", "PERL", "PYTHON"];

const NAMING_A_PROGRAM: &[&str] = &["PAGER", "EDITOR", "VISUAL", "SSH_ASKPASS"];

const USED_UNNAMED: &[&str] = &["sh", "ssh", "less", "vi", "gpg", "gpgsm", "ssh-keygen"];

const PROGRAM_KEYS: &[&str] = &[
    "editor",
    "pager",
    "sshcommand",
    "askpass",
    "gitproxy",
    "alternaterefscommand",
    "program",
    "external",
    "command",
    "cmd",
    "textconv",
    "driver",
    "clean",
    "smudge",
    "process",
    "path",
    "difffilter",
    "defaultkeycommand",
    "packobjectshook",
    "recentobjectshook",
    "tunnel",
    "vcs",
];

const FILE_KEYS: &[&str] = &[
    "hookspath",
    "excludesfile",
    "attributesfile",
    "template",
    "templatedir",
    "allowedsignersfile",
    "revocationfile",
    "cookiefile",
    "eventtarget",
    "normaltarget",
    "perftarget",
    "sslcert",
    "sslkey",
    "sslcainfo",
    "sslcapath",
    "proxysslcert",
    "proxysslkey",
    "proxysslcainfo",
    "ignorerevsfile",
    "orderfile",
    "skiplist",
];

const SWITCH: &[&str] = &["true", "false", "yes", "no", "on", "off", "1", "0", ""];

const STRATEGIES: &[&str] = &["ort", "recursive", "resolve", "octopus", "ours", "subtree"];

const DRIVERS: &[&str] = &["text", "binary", "union"];

const LFS_DRIVERS: &[&str] = &[
    "git-lfs clean %f",
    "git-lfs smudge %f",
    "git-lfs smudge --skip %f",
];

const REPOSITORY_TEXT: &[&str] = &["%f", "%P", "%S", "%X", "%Y"];

/// The folders an agent may write, and where the programs of its calls are found.
pub(super) struct Reach {
    path: Vec<PathBuf>,
    home: Option<PathBuf>,
    ours: Vec<PathBuf>,
    named: Vec<String>,
}

/// Returns the value of the variable `name`.
fn variable<'a>(env: &'a Variables, name: &str) -> Option<&'a str> {
    let found = env.iter().rev().find(|(n, _)| n == name);
    found.map(|(_, value)| value.as_str())
}

/// Whether each variable that changes what git loads or starts is the same in `env` and `own`.
fn alike(env: &Variables, own: &Variables) -> bool {
    let compared = |name: &str| {
        COMPARED.contains(&name) || COMPARED_STARTS.iter().any(|start| name.starts_with(start))
    };
    env.iter()
        .chain(own)
        .filter(|(name, _)| compared(name))
        .all(|(name, value)| {
            variable(env, name) == variable(own, name)
                && !value.contains(char::REPLACEMENT_CHARACTER)
        })
}

/// Whether a value switches something on or off and names nothing.
fn switches(value: &str) -> bool {
    SWITCH.contains(&value.to_ascii_lowercase().as_str())
}

/// Whether a `rebase` setting has a pull open no editor.
pub(super) fn rebases_plainly(value: &str) -> bool {
    switches(value) || matches!(value, "merges" | "m")
}

/// Whether git's own text for a driver, such as a file name, can only be a plain argument.
fn driver_text_ok(value: &str) -> bool {
    let holds = |word: &str| REPOSITORY_TEXT.iter().any(|text| word.contains(text));
    if !holds(value) || LFS_DRIVERS.contains(&value) {
        return true;
    }
    let mut ended = false;
    for word in value.split(' ').filter(|word| !word.is_empty()) {
        if holds(word) && !ended {
            return false;
        }
        ended |= word == "--";
    }
    !value.contains(['\'', '"'])
}

/// Whether every pinned key is written out, so that none is read from a file.
fn pins_keys(value: &str) -> bool {
    value.split(';').all(|key| key.starts_with("sha256//"))
}

impl Reach {
    /// Reads where programs come from for a git call with `env` in `workspace`, or refuses it.
    pub fn new(env: &Variables, own: &Variables, workspace: &Path) -> Proof<Self> {
        if !alike(env, own) {
            return Err(OTHER_VARIABLE);
        }
        let mut reach = Self::searching(env, workspace)?;
        let named = NAMING_A_PROGRAM.iter().filter_map(|n| variable(env, n));
        reach.named = named.filter(|v| !v.is_empty()).map(str::to_owned).collect();
        Ok(reach)
    }

    /// Reads where programs come from for any call with `env` in `workspace`.
    pub fn searching(env: &Variables, workspace: &Path) -> Proof<Self> {
        let path = variable(env, "PATH").ok_or(ODD_PATH)?;
        let home = variable(env, "HOME");
        let unclear = |text: &str| text.contains(char::REPLACEMENT_CHARACTER);
        if unclear(path) || home.is_some_and(unclear) {
            return Err(ODD_PATH);
        }
        let path: Vec<PathBuf> = std::env::split_paths(path).collect();
        if !path.iter().all(|folder| folder.is_absolute()) {
            return Err(ODD_PATH);
        }
        let home = home.map(PathBuf::from);
        let mut reach = Self {
            path,
            home: home.filter(|home| home.is_absolute()),
            ours: Vec::new(),
            named: Vec::new(),
        };
        reach.add(workspace);
        Ok(reach)
    }

    /// Refuses a search path that leads into a project, once every project folder is added.
    pub fn judge_path(&self) -> Proof<()> {
        if self.path.iter().any(|folder| self.inside(folder)) {
            return Err(OWN_PROGRAM);
        }
        Ok(())
    }

    /// Refuses the program the word `word` starts when it is, or leads to, one of the project.
    pub fn judge_program(&self, word: &str) -> Proof<()> {
        let named = PathBuf::from(word);
        let file = if !word.contains('/') {
            self.find(word)?
        } else if named.is_absolute() {
            Some(named)
        } else {
            return Err(OWN_PROGRAM);
        };
        let ours = file.is_some_and(|file| self.inside(&file));
        (!ours).then_some(()).ok_or(OWN_PROGRAM)
    }

    /// Judges every program the variables lead git to, once every project folder is added.
    pub fn judge(&self) -> Proof<()> {
        self.judge_path()?;
        if !self.named.iter().all(|value| self.pager_ok(value)) {
            return Err(OWN_PROGRAM);
        }
        for name in USED_UNNAMED {
            if self.find(name)?.is_some_and(|file| self.inside(&file)) {
                return Err(OWN_PROGRAM);
            }
        }
        Ok(())
    }

    /// Whether `folder` is the user's home folder or holds it.
    pub fn holds_home(&self, folder: &Path) -> bool {
        let home = self.home.as_deref();
        home.and_then(|home| std::fs::canonicalize(home).ok())
            .is_some_and(|home| home.starts_with(folder))
    }

    /// Counts `folder` among those an agent may write.
    pub fn add(&mut self, folder: &Path) {
        let real = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
        for folder in [folder.to_owned(), real] {
            if !self.ours.contains(&folder) {
                self.ours.push(folder);
            }
        }
    }

    /// Returns the program the word `git` starts, which only the system may supply.
    pub fn git(&self, word: &str) -> Proof<PathBuf> {
        let named = Path::new(word);
        let file = if word.contains('/') {
            named.is_absolute().then(|| named.to_owned())
        } else {
            self.find(word)?
        };
        trusted_file(&file.ok_or(UNTRUSTED_GIT)?)
    }

    /// Returns the first program called `name` on the search path.
    fn find(&self, name: &str) -> Proof<Option<PathBuf>> {
        for folder in &self.path {
            let file = folder.join(name);
            match std::fs::metadata(&file) {
                Ok(meta) if meta.is_file() && meta.permissions().mode() & 0o111 != 0 => {
                    return Ok(Some(file));
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(_) => return Err(ODD_PATH),
            }
        }
        Ok(None)
    }

    /// Whether `path` is, or leads, inside a folder an agent may write.
    pub fn inside(&self, path: &Path) -> bool {
        let ours = |path: &Path| self.ours.iter().any(|folder| path.starts_with(folder));
        if ours(path) {
            return true;
        }
        for part in path.ancestors() {
            match std::fs::canonicalize(part) {
                Ok(real) => {
                    let rest = path.strip_prefix(part).unwrap_or(Path::new(""));
                    let climbs = rest.components().any(|c| c == Component::ParentDir);
                    return climbs || ours(&real.join(rest));
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => return true,
            }
        }
        true
    }

    /// Whether `value` names a file outside the project, relative only to `base`.
    fn file_ok(&self, value: &str, base: Option<&Path>) -> bool {
        let named = match (value.strip_prefix("~/"), &self.home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(value),
        };
        let file = match base {
            _ if value.is_empty() || (value.starts_with('~') && !named.is_absolute()) => {
                return false
            }
            _ if named.is_absolute() => named,
            Some(base) => base.join(named),
            None => return false,
        };
        !self.inside(&file)
    }

    /// Whether each command of a plain pipe `value` runs nothing of the project.
    fn pager_ok(&self, value: &str) -> bool {
        value
            .split('|')
            .all(|part| self.command_ok(part.trim_matches(' ')))
    }

    /// Whether the command line `value` runs nothing of the project.
    fn command_ok(&self, value: &str) -> bool {
        self.line_ok(value, false)
    }

    /// Whether the command line `value` runs nothing of the project, where only `ssh` may launch.
    fn ssh_ok(&self, value: &str) -> bool {
        self.line_ok(value, true)
    }

    /// Whether a command line runs nothing of the project, with or without `ssh` as its program.
    fn line_ok(&self, value: &str, ssh: bool) -> bool {
        let home = self.home.as_ref().map(|home| home.to_string_lossy());
        let whole = |word: &str| match (word.strip_prefix("~/"), &home) {
            (Some(rest), Some(home)) => format!("{home}/{rest}"),
            _ => word.to_owned(),
        };
        let value: Vec<String> = value.split(' ').map(whole).collect();
        let Some(words) = simple_command_tokens(&value.join(" ")) else {
            return false;
        };
        let Some((program, rest)) = words.split_first() else {
            return false;
        };
        let name = basename(program);
        let runs = name == "git" || launches(name) || RUNNERS.contains(&name);
        let found = if program.contains('/') {
            Some(PathBuf::from(program))
        } else {
            self.find(program).ok().flatten()
        };
        found.is_some_and(|file| file.is_absolute() && !self.inside(&file))
            && (!runs || (ssh && name == "ssh"))
            && rest.iter().all(|word| {
                let option = name == "ssh" && word.to_ascii_lowercase().contains("command");
                !option && self.word_ok(word)
            })
    }

    /// Whether an argument names no file of the project and holds no command.
    fn word_ok(&self, word: &str) -> bool {
        if word.starts_with('+') || word.contains(char::is_whitespace) {
            return false;
        }
        if let Some(at) = word.find('/') {
            let (before, path) = word.split_at(at);
            let short = before.len() == 2 && before.starts_with('-');
            return (before.is_empty() || short || before.ends_with('='))
                && !self.inside(Path::new(path));
        }
        let value = word.split_once('=').map(|(_, value)| value);
        let short = word.starts_with('-').then(|| word.get(2..)).flatten();
        let names = [Some(word), value, short];
        !matches!(word, "." | "..")
            && names.into_iter().flatten().all(|name| {
                let is_dir = |m: std::fs::Metadata| m.is_dir();
                name.is_empty()
                    || self
                        .ours
                        .iter()
                        .all(|folder| match std::fs::metadata(folder.join(name)) {
                            Ok(meta) => is_dir(meta),
                            Err(e) => e.kind() == ErrorKind::NotFound,
                        })
            })
    }

    /// Whether a credential helper runs nothing of the project.
    fn helper_ok(&self, value: &str) -> bool {
        if let Some(line) = value.strip_prefix('!') {
            return self.command_ok(line);
        }
        if value.is_empty() || value.starts_with(['/', '~']) {
            return value.is_empty() || self.command_ok(value);
        }
        let words = simple_command_tokens(value).unwrap_or_default();
        words.split_first().is_some_and(|(name, rest)| {
            let found = self.find(&format!("git-credential-{name}"));
            !name.contains('/')
                && found.is_ok_and(|file| file.is_none_or(|file| !self.inside(&file)))
                && rest.iter().all(|word| self.word_ok(word))
        })
    }

    /// Whether a value is written as a file of the project.
    fn names_our_file(&self, value: &str) -> bool {
        value.split_whitespace().any(|word| {
            let climbs = ["./", "../"].iter().any(|start| word.starts_with(start));
            let ours = || {
                let mut places = self.ours.iter().map(|folder| folder.join(word));
                places.any(|file| match std::fs::metadata(&file) {
                    Ok(_) => self.inside(&file),
                    Err(e) => !matches!(
                        e.kind(),
                        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidFilename
                    ),
                })
            };
            climbs || (word.contains('/') && ours())
        })
    }

    /// Whether one of the user's own settings has a call of `sub` run or read nothing of the project.
    pub fn setting_ok(&self, setting: &Setting, sub: &str) -> bool {
        let value = setting.value.unwrap_or("true");
        let (section, subsection, name) = setting.parts();
        if !user_keys::known(setting) {
            return false;
        }
        match (section, subsection, name) {
            (section, ..) if user_keys::unused(section) => true,
            ("alias", None, name) => name != sub,
            ("alias", Some(name), _) => name != sub,
            ("include", None, "path") | ("includeif", Some(_), "path") => {
                self.file_ok(value, setting.file.and_then(Path::parent))
            }
            ("credential", _, "helper") => self.helper_ok(value),
            ("submodule", Some(_), "update") => value
                .strip_prefix('!')
                .is_none_or(|line| self.command_ok(line)),
            ("url", Some(base), "insteadof" | "pushinsteadof") => starts_far(base),
            ("protocol", Some("http" | "https" | "ssh" | "git"), "allow") => true,
            ("protocol", _, "allow") => matches!(value, "never" | "user"),
            ("pull", None, "rebase") | ("branch", Some(_), "rebase") => rebases_plainly(value),
            ("safe", None, "directory") | ("maintenance", None, "repo") => true,
            ("pager", ..) => switches(value) || self.pager_ok(value),
            ("core" | "delta", _, "pager") | ("interactive", None, "difffilter") => {
                value.is_empty() || self.pager_ok(value)
            }
            ("core", None, "fsmonitor") => switches(value) || self.command_ok(value),
            ("core", None, "sshcommand") => value.is_empty() || self.ssh_ok(value),
            ("pull", None, "twohead" | "octopus") => {
                value.split(' ').all(|name| STRATEGIES.contains(&name))
            }
            ("merge", Some(_), "recursive") => DRIVERS.contains(&value),
            ("mailmap", None, "file") => self.file_ok(value, None),
            ("http", _, "pinnedpubkey") => pins_keys(value) || self.file_ok(value, None),
            ("trace2", ..) if switches(value) => true,
            (_, _, name) if FILE_KEYS.contains(&name) => self.file_ok(value, None),
            (_, _, name) if PROGRAM_KEYS.contains(&name) => {
                value.is_empty() || (driver_text_ok(value) && self.command_ok(value))
            }
            _ => !self.names_our_file(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project with a file in it, beside a home with a program in it.
    struct Beside {
        _tmp: tempfile::TempDir,
        project: PathBuf,
        reach: Reach,
    }

    impl Beside {
        fn new() -> Self {
            let tmp = tempfile::tempdir().expect("tmp");
            let root = std::fs::canonicalize(tmp.path()).expect("canon");
            let (project, home) = (root.join("ws"), root.join("home"));
            for file in [
                project.join("run"),
                project.join("bin/planted"),
                home.join("tool"),
                home.join("ssh"),
            ] {
                std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
                std::fs::write(&file, "#!/bin/sh\n").expect("file");
                let mode = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(&file, mode).expect("mode");
            }
            std::os::unix::fs::symlink(project.join("run"), home.join("linked")).expect("link");
            let path = format!("/usr/bin:/bin:{}", project.join("bin").display());
            let env = vec![
                ("HOME".to_owned(), home.to_string_lossy().into_owned()),
                ("PATH".to_owned(), path),
            ];
            let reach = Reach::new(&env, &env, &project).expect("plain");
            Self {
                _tmp: tmp,
                project,
                reach,
            }
        }

        fn judged(&self, key: &str, value: &str) -> bool {
            let setting = Setting {
                scope: "global",
                file: Some(Path::new("/nowhere/config")),
                key,
                value: Some(value),
            };
            self.reach.setting_ok(&setting, "status")
        }
    }

    /// The user's own settings pass while what they name is outside the project.
    #[test]
    fn a_users_setting_is_judged_by_what_it_names() {
        let beside = Beside::new();
        let ours = beside.project.join("run").to_string_lossy().into_owned();
        for (key, value) in [
            ("core.pager", "cat"),
            ("core.pager", "~/tool -FRX --side=yes"),
            ("core.pager", "/bin/cat -u"),
            ("pager.log", "false"),
            ("core.fsmonitor", "true"),
            ("core.sshcommand", "~/ssh -i ~/.ssh/key"),
            ("core.pager", ""),
            ("mergetool.x.cmd", "x \"$MERGED\""),
            ("core.excludesfile", "~/.gitignore"),
            ("core.hookspath", "~/hooks"),
            ("filter.x.clean", "cat -- %f"),
            ("credential.helper", ""),
            ("credential.helper", "cache --timeout=3600"),
            (
                "credential.https://example.com.helper",
                "!/bin/cat auth git",
            ),
            ("alias.st", "!./run"),
            ("include.path", "more"),
            ("include.path", "~/more"),
            ("url.git@example.com:.insteadof", "https://example.com/"),
            ("user.signingkey", "ssh-ed25519 AAAA/b"),
            ("safe.directory", &beside.project.to_string_lossy()),
            ("user.name", "a b"),
        ] {
            assert!(beside.judged(key, value), "{key} = {value}");
        }
        for value in [
            ours.as_str(),
            "./run",
            "run",
            ".git/hooks/x",
            "planted",
            "~/linked",
            "missing-program",
            "cat run",
            "cat ./run",
            "cat --file=run",
            "cat --file=.git/x",
            "cat -frun",
            "cat ..",
            "cat | sh",
            "sh run",
            "env cat",
            "git status",
            "make",
            "X=1 cat",
            "~other/x",
        ] {
            for key in [
                "core.pager",
                "core.editor",
                "core.askpass",
                "gpg.program",
                "diff.external",
                "diff.x.textconv",
                "merge.x.driver",
                "filter.x.process",
                "trailer.x.cmd",
                "hook.x.command",
            ] {
                assert!(!beside.judged(key, value), "{key} = {value}");
            }
            let helper = format!("!{value}");
            assert!(!beside.judged("credential.helper", &helper), "{helper}");
        }
        for (key, value) in [
            ("core.fsmonitor", ".git/hooks/fsm"),
            ("pager.log", "./run"),
            ("core.sshcommand", "~/ssh -o ProxyCommand=x"),
            ("core.sshcommand", "~/ssh -F run"),
            ("core.pager", "~/ssh host"),
            ("core.editor", "~/ssh host"),
            ("gpg.program", "~/ssh"),
            ("core.hookspath", ".git/tools"),
            ("core.hookspath", &beside.project.to_string_lossy()),
            ("core.attributesfile", "attributes"),
            ("commit.template", ".gitmessage"),
            ("init.templatedir", "~other/x"),
            ("credential.helper", "../x"),
            ("credential.helper", &ours),
            ("alias.status", "!cat"),
            ("alias.status.command", "cat"),
            ("include.path", &ours),
            ("includeif.gitdir:/.path", &ours),
            ("submodule.x.update", "!./run"),
            ("url./srv/x.insteadof", "https://example.com/"),
            ("user.signingkey", "./run"),
            ("made.up", "bin/planted"),
        ] {
            assert!(!beside.judged(key, value), "{key} = {value}");
        }
    }

    /// A value that leads to a folder of the project, or nowhere that can be read, asks.
    #[test]
    fn a_value_that_cannot_be_followed_asks() {
        let beside = Beside::new();
        let round = beside.project.join("round");
        std::os::unix::fs::symlink(&round, &round).expect("link");
        let folder = beside.project.join("bin").to_string_lossy().into_owned();
        for value in [folder.as_str(), "round/x"] {
            assert!(!beside.judged("user.signingkey", value), "{value}");
        }
        let long = format!("ssh-rsa {}/b", "A".repeat(300));
        for value in ["ssh-ed25519 AAAA/b", long.as_str()] {
            assert!(beside.judged("user.signingkey", value), "{value}");
        }
    }

    /// A pager may be a plain pipe of programs that are all outside the project.
    #[test]
    fn every_program_of_a_piped_pager_is_judged() {
        let beside = Beside::new();
        for value in ["cat | ~/tool -RFX", "~/tool|cat -u | cat"] {
            assert!(beside.judged("core.pager", value), "{value}");
            assert!(beside.judged("pager.log", value), "{value}");
            assert!(!beside.judged("core.editor", value), "{value}");
        }
        for value in [
            "cat | ./run",
            "planted | cat",
            "cat | sh",
            "cat || cat",
            "cat |",
            "cat |\n./run",
            "cat\n| cat",
            "cat |\tcat",
            "cat | ~/tool; cat",
            "cat | ~/tool > x",
            "cat | ~/tool '+!run'",
            "~/tool '+!run'",
            "cat --pager='sh run'",
            "cat | ~/tool $X",
        ] {
            assert!(!beside.judged("core.pager", value), "{value}");
        }
    }

    /// A variable that decides what git loads must be the app's own, and name nothing of the project.
    #[test]
    fn variables_that_change_what_git_loads_are_the_apps_own() {
        let beside = Beside::new();
        let home = beside.reach.home.clone().expect("home");
        let own = vec![
            ("HOME".to_owned(), home.to_string_lossy().into_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ];
        let read = |env: &Variables, own: &Variables| {
            Reach::new(env, own, &beside.project).is_ok_and(|reach| reach.judge().is_ok())
        };
        assert!(read(&own, &own));
        let with = |name: &str, value: &str| {
            let mut env = own.clone();
            env.push((name.to_owned(), value.to_owned()));
            env
        };
        for name in COMPARED.iter().chain(&["LD_PRELOAD", "PERL5LIB"]) {
            assert!(!read(&with(name, "/other"), &own), "{name} set");
            assert!(!read(&own, &with(name, "/other")), "{name} taken out");
        }
        assert!(read(&with("OTHER", "x"), &own));
        for (name, value, covered) in [
            ("PAGER", "cat", true),
            ("PAGER", "", true),
            ("PAGER", "./run", false),
            ("VISUAL", "sh run", false),
            ("EDITOR", ".git/x", false),
            ("SSH_ASKPASS", "run", false),
            ("PATH", "/usr/bin:", false),
            ("PATH", "/usr/bin:bin", false),
        ] {
            let same = with(name, value);
            assert_eq!(read(&same, &same), covered, "{name}={value}");
        }
        let planted = beside.project.join("bin");
        std::fs::copy(beside.project.join("run"), planted.join("ssh")).expect("ssh");
        let first = with("PATH", &format!("{}:/usr/bin", planted.display()));
        assert!(!read(&first, &first), "the project supplies ssh");
    }

    /// Only a program the system owns, in folders only it can change, is git.
    #[test]
    fn only_the_systems_git_is_started() {
        let beside = Beside::new();
        let ours = beside.project.join("run");
        let home = beside.reach.home.clone().expect("home");
        assert!(beside.reach.git("cat").is_ok());
        assert!(beside.reach.git("/bin/cat").is_ok(), "through a link");
        let link = home.join("cat");
        std::os::unix::fs::symlink("/usr/bin/cat", &link).expect("link");
        for word in [
            ours.to_string_lossy().as_ref(),
            home.join("tool").to_string_lossy().as_ref(),
            link.to_string_lossy().as_ref(),
            "planted",
            "./run",
            "bin/cat",
            "missing-program",
            "/usr/bin",
            "/etc/passwd",
        ] {
            assert!(beside.reach.git(word).is_err(), "{word}");
        }
    }
}
