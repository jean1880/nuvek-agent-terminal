use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use agent_core::agent_lock::{Plan, Step};

use super::{open, text};

const LINK_FILE_CAP: u64 = 4096;
const MOST_ENTRIES: usize = 1_000_000;
const MOST_REPOSITORIES: usize = 200;
const MOST_INCLUDES: usize = 50;
const GIT_SECS: u64 = 10;

/// Reads a small regular file of git's own, never through a link.
fn read_small(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > LINK_FILE_CAP {
        return None;
    }
    let mut out = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(LINK_FILE_CAP)
        .read_to_string(&mut out)
        .ok()?;
    Some(out.trim_end_matches(['\n', '\r']).to_owned())
}

/// Returns whether a folder is laid out as a git folder.
fn is_git_folder(path: &Path) -> bool {
    path.join("HEAD").is_file() && path.join("objects").is_dir() && path.join("refs").is_dir()
}

/// Returns the git folder a linked worktree's `.git` file shares, if it leads back.
fn shared_by(file: &Path) -> Option<PathBuf> {
    let top = file.parent()?;
    let named = read_small(file)?;
    let own = std::fs::canonicalize(top.join(named.strip_prefix("gitdir: ")?)).ok()?;
    let worktrees = own.parent().filter(|p| p.ends_with("worktrees"))?;
    let shared = worktrees.parent()?.to_path_buf();
    let back = std::fs::canonicalize(own.join(read_small(&own.join("gitdir"))?)).ok()?;
    let common = std::fs::canonicalize(own.join(read_small(&own.join("commondir"))?)).ok()?;
    (is_git_folder(&shared) && back == std::fs::canonicalize(file).ok()? && common == shared)
        .then_some(shared)
}

/// The repositories in a project and what of them must not change.
struct Closing<'a> {
    folder: &'a Path,
    home: &'a Path,
    closed: BTreeSet<PathBuf>,
    tops: Vec<PathBuf>,
}

/// Returns a path without `.` and `..`, read as text.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

impl Closing<'_> {
    /// Finds every repository in the project, refusing a project too large to look through.
    fn find(&mut self) -> Result<(), String> {
        let mut waiting = std::collections::VecDeque::from([self.folder.to_path_buf()]);
        let mut seen = 0;
        while let Some(dir) = waiting.pop_front() {
            if dir != self.folder && is_git_folder(&dir) {
                self.repository(dir.clone(), dir)?;
                continue;
            }
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                seen += 1;
                if seen > MOST_ENTRIES {
                    return Err("the project has too many files to look for repositories".into());
                }
                if entry.file_name().eq_ignore_ascii_case(".git") {
                    self.repository(dir.clone(), entry.path())?;
                } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    waiting.push_back(entry.path());
                }
            }
        }
        Ok(())
    }

    /// Notes a repository by its top folder and the git folder or file to close.
    fn repository(&mut self, top: PathBuf, git: PathBuf) -> Result<(), String> {
        if std::fs::symlink_metadata(&git).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{} is a link", git.display()));
        }
        if self.tops.len() >= MOST_REPOSITORIES {
            return Err("the project holds too many repositories".to_owned());
        }
        self.tops.push(top);
        self.closed.insert(git);
        Ok(())
    }

    /// Returns where a name in git's settings leads, if that is in the project.
    fn in_project(&self, base: &Path, name: &str) -> Option<PathBuf> {
        let path = match name.strip_prefix("~/") {
            Some(rest) => self.home.join(rest),
            None => lexical(&base.join(name)),
        };
        if path.starts_with(self.folder) {
            return Some(path);
        }
        std::fs::canonicalize(path)
            .ok()
            .filter(|real| real.starts_with(self.folder))
    }

    /// Closes what a setting names in the project.
    fn close(&mut self, path: PathBuf) -> Result<(), String> {
        let real = std::fs::canonicalize(&path).map_err(|_| {
            format!(
                "git's settings name {}, which does not exist",
                path.display()
            )
        })?;
        if real != path {
            return Err(format!(
                "git's settings name {}, which is reached through a link",
                path.display()
            ));
        }
        if self.folder.starts_with(&path) {
            return Err("git's settings name the project folder itself".to_owned());
        }
        self.closed.insert(path);
        Ok(())
    }

    /// Closes what one value names, if any word of it is a file or a path in the project.
    fn close_words(&mut self, base: &Path, value: &str) -> Result<(), String> {
        let ends = |c: char| c.is_whitespace() || "'\"`;|&()<>=,".contains(c);
        for word in value.split(ends).filter(|word| !word.is_empty()) {
            let Some(path) = self.in_project(base, word) else {
                continue;
            };
            let meant = if word.contains('/') {
                path.exists() && !self.folder.starts_with(&path)
            } else {
                path.is_file()
            };
            if meant {
                self.close(path)?;
            }
        }
        Ok(())
    }

    /// Closes everything the effective settings of the repository at `top` name.
    fn settings(&mut self, top: &Path) -> Result<(), String> {
        let mut files: Vec<Option<PathBuf>> = vec![None];
        let mut read = 0;
        while let Some(file) = files.pop() {
            read += 1;
            if read > MOST_INCLUDES {
                return Err("git's settings include too many files".to_owned());
            }
            for (origin, key, value) in listed(top, self.home, file.as_deref())? {
                let includes = key == "include.path"
                    || (key.starts_with("includeif.") && key.ends_with(".path"));
                if includes {
                    let base = top.join(origin);
                    let base = base.parent().unwrap_or(top);
                    if let Some(path) = self.in_project(base, &value) {
                        if !self.closed.contains(&path) {
                            self.close(path.clone())?;
                            files.push(Some(path));
                        }
                    }
                } else if ["core.hookspath", "core.attributesfile"].contains(&key.as_str()) {
                    let path = self.in_project(top, &value);
                    if let Some(path) = path.filter(|_| !value.is_empty()) {
                        self.close(path)?;
                    }
                } else {
                    self.close_words(top, &value)?;
                }
            }
        }
        Ok(())
    }

    /// Adds the steps: every folder on the way held in place, then each closed path.
    fn plan(&self, plan: &mut Plan) -> Result<(), String> {
        let mut held = BTreeSet::new();
        for path in &self.closed {
            if path
                .ancestors()
                .skip(1)
                .any(|above| self.closed.contains(above))
            {
                continue;
            }
            let way: Vec<&Path> = path
                .ancestors()
                .skip(1)
                .take_while(|above| *above != self.folder)
                .collect();
            for above in way.into_iter().rev() {
                if held.insert(above.to_path_buf()) {
                    open(plan, above)?;
                }
            }
            plan.steps.push(Step::show(text(path)?));
        }
        Ok(())
    }
}

/// Returns git's effective settings for `top`, or those of one file, each with its origin.
fn listed(
    top: &Path,
    home: &Path,
    file: Option<&Path>,
) -> Result<Vec<(String, String, String)>, String> {
    let mut cmd = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| name.starts_with("GIT_")) {
            cmd.env_remove(name);
        }
    }
    cmd.current_dir(top).env("HOME", home).arg("config");
    if let Some(file) = file {
        cmd.arg("--file").arg(file);
    }
    cmd.args(["--list", "--includes", "--show-origin", "-z"]);
    let out = crate::exec::run_command_in_group(cmd, "git", GIT_SECS)?;
    if !out.status.success() {
        return Err(format!(
            "git's settings in {} could not be read",
            top.display()
        ));
    }
    let listing = String::from_utf8(out.stdout)
        .map_err(|_| "git's settings are not valid UTF-8".to_owned())?;
    let mut fields = listing.split('\0');
    let mut found = Vec::new();
    while let (Some(origin), Some(entry)) = (fields.next(), fields.next()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        let origin = origin.strip_prefix("file:").unwrap_or("");
        found.push((origin.to_owned(), key.to_lowercase(), value.to_owned()));
    }
    Ok(found)
}

/// Refuses a project that is a git folder itself or lies in one, which has no files to work on.
pub fn refuse_git_folder(folder: &Path) -> Result<(), String> {
    match folder.ancestors().find(|dir| is_git_folder(dir)) {
        Some(git) if git == folder => Err(format!(
            "{} is a git repository without working files (a bare repository); \
             open a folder it is checked out in instead",
            git.display()
        )),
        Some(git) => Err(format!(
            "the folder is inside {}, where git keeps its own files",
            git.display()
        )),
        None => Ok(()),
    }
}

/// Closes `names` and a project's repositories, and returns the shared git folder outside it.
pub fn close(
    plan: &mut Plan,
    folder: &Path,
    home: &Path,
    names: &[PathBuf],
) -> Result<Option<PathBuf>, String> {
    let mut closing = Closing {
        folder,
        home,
        closed: names.iter().cloned().collect(),
        tops: Vec::new(),
    };
    closing.find()?;
    let above = folder
        .ancestors()
        .take_while(|dir| !home.starts_with(dir))
        .find(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok());
    let mut outside = None;
    if let Some(top) = above {
        let git = top.join(".git");
        outside = if git.is_dir() {
            Some(git)
        } else {
            shared_by(&git)
        };
        outside = outside.filter(|git| !git.starts_with(folder) && !home.starts_with(git));
        if top != folder {
            closing.tops.push(top.to_path_buf());
        }
    }
    if crate::git::git_installed() {
        for top in closing.tops.clone() {
            closing.settings(&top)?;
        }
    }
    if let Some(git) = &outside {
        plan.steps.push(Step::show(text(git)?));
    }
    closing.plan(plan)?;
    Ok(outside)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn closed(folder: &Path, home: &Path) -> Result<Plan, String> {
        let mut plan = Plan {
            bwrap: String::new(),
            folder: String::new(),
            empty: String::new(),
            steps: Vec::new(),
            writable: Vec::new(),
        };
        close(&mut plan, folder, home, &[]).map(|_| plan)
    }

    #[test]
    fn a_git_folder_opened_as_the_project_is_refused() {
        let (_tmp, root, main) = setup();
        git(&root, &["init", "-q", "--bare", "bare"]);
        for folder in [
            root.join("bare"),
            root.join("bare/hooks"),
            main.join(".git"),
        ] {
            assert!(refuse_git_folder(&folder).is_err(), "{}", folder.display());
        }
        let why = refuse_git_folder(&root.join("bare")).unwrap_err();
        assert!(why.contains("a bare repository"), "{why}");
        for folder in [main.clone(), root.join("side"), root] {
            assert!(refuse_git_folder(&folder).is_ok(), "{}", folder.display());
        }
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        let main = root.join("main");
        std::fs::create_dir(&main).expect("dir");
        git(&main, &["init", "-q", "."]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&main, &["worktree", "add", "-q", "../side"]);
        (tmp, root.clone(), main)
    }

    fn shows(plan: &Plan, path: &Path) -> bool {
        plan.steps
            .contains(&Step::show(path.to_str().expect("utf-8")))
    }

    #[test]
    fn a_repository_is_closed_whole_from_its_main_folder_and_a_worktree() {
        let (_tmp, root, main) = setup();
        let home = root.join("home");
        let plan = closed(&main, &home).expect("plan");
        assert!(plan.writable.is_empty());
        assert!(shows(&plan, &main.join(".git")));
        let plan = closed(&root.join("side"), &home).expect("plan");
        assert!(plan.writable.is_empty());
        assert!(shows(&plan, &root.join("side/.git")));
        assert!(shows(&plan, &main.join(".git")));
    }

    #[test]
    fn a_git_file_that_is_not_led_back_to_shows_nothing_else() {
        let (_tmp, root, main) = setup();
        let evil = root.join("evil");
        std::fs::create_dir(&evil).expect("dir");
        for target in [main.join(".git/worktrees/side"), main.join(".git")] {
            std::fs::write(evil.join(".git"), format!("gitdir: {}\n", target.display()))
                .expect("write");
            assert_eq!(shared_by(&evil.join(".git")), None, "{}", target.display());
        }
    }

    #[test]
    fn a_linked_git_folder_is_refused() {
        let (_tmp, root, main) = setup();
        let evil = root.join("evil");
        std::fs::create_dir(&evil).expect("dir");
        std::os::unix::fs::symlink(main.join(".git"), evil.join(".git")).expect("link");
        assert!(closed(&evil, &root.join("home")).is_err());
    }

    #[test]
    fn a_nested_repository_is_closed_and_the_way_to_it_held() {
        let (_tmp, root, main) = setup();
        for inner in ["a/b", "a/c"] {
            std::fs::create_dir_all(main.join(inner)).expect("dir");
            git(&main.join(inner), &["init", "-q", "."]);
        }
        git(&main, &["init", "-q", "--bare", "a/bare"]);
        let plan = closed(&main, &root.join("home")).expect("plan");
        for path in [".git", "a/b/.git", "a/c/.git", "a/bare"] {
            assert!(shows(&plan, &main.join(path)), "{path}");
        }
        let held: Vec<_> = plan.writable.iter().map(|w| w.path.clone()).collect();
        let at = |p: &str| main.join(p).to_str().expect("utf-8").to_owned();
        assert_eq!(held, [at("a"), at("a/b"), at("a/c")]);
    }

    #[test]
    fn what_the_settings_name_in_the_project_is_closed() {
        let (_tmp, root, main) = setup();
        std::fs::create_dir_all(main.join(".husky")).expect("dir");
        std::fs::create_dir_all(main.join("tools")).expect("dir");
        for file in [
            "shared.cfg",
            "nested.cfg",
            "attrs",
            "clean.sh",
            "tools/f.sh",
            "free.sh",
        ] {
            std::fs::write(main.join(file), "").expect("file");
        }
        std::fs::write(main.join("shared.cfg"), "[include]\n\tpath = nested.cfg\n").expect("file");
        for (key, value) in [
            ("core.hooksPath", ".husky"),
            ("core.attributesFile", "attrs"),
            ("includeIf.onbranch:never.path", "../shared.cfg"),
            ("filter.a.clean", "sh clean.sh %f"),
            ("filter.b.smudge", "sh -c './tools/f.sh'"),
            ("alias.b", "!make tools"),
        ] {
            git(&main, &["config", key, value]);
        }
        let plan = closed(&main, &root.join("home")).expect("plan");
        for path in [
            ".husky",
            "attrs",
            "shared.cfg",
            "nested.cfg",
            "clean.sh",
            "tools/f.sh",
        ] {
            assert!(shows(&plan, &main.join(path)), "{path}: {:?}", plan.steps);
        }
        assert!(!shows(&plan, &main.join("free.sh")));
        assert!(
            !shows(&plan, &main.join("tools")),
            "a plain word is no path"
        );
    }

    #[test]
    fn a_setting_that_names_what_cannot_be_closed_is_refused() {
        let (_tmp, root, main) = setup();
        let home = root.join("home");
        std::fs::create_dir(main.join("real")).expect("dir");
        std::os::unix::fs::symlink("real", main.join("linked")).expect("link");
        for name in ["missing", "linked", "."] {
            git(&main, &["config", "core.hooksPath", name]);
            assert!(closed(&main, &home).is_err(), "{name}");
        }
        git(&main, &["config", "core.hooksPath", "real"]);
        assert!(closed(&main, &home).is_ok());
    }
}
