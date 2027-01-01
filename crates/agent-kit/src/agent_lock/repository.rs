use std::io::Read;
use std::path::{Path, PathBuf};

use agent_core::agent_lock::{Plan, Step};

use super::{open as open_folder, text};

const LINK_FILE_CAP: u64 = 4096;
const FIXED_FILES: [&str; 4] = ["config", "config.worktree", "commondir", "gitdir"];
const MAIN_CHECKOUT_FILES: [&str; 2] = ["HEAD", "index"];
const MOST_MODULE_FOLDERS: usize = 2_000;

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

/// A repository as a folder uses it: its own git folder, and the one it shares.
struct Repository {
    own: PathBuf,
    shared: PathBuf,
}

/// Returns the repository a linked worktree's `.git` file leads to, if it leads back.
fn linked(file: &Path) -> Option<Repository> {
    let top = file.parent()?;
    let named = read_small(file)?;
    let own = std::fs::canonicalize(top.join(named.strip_prefix("gitdir: ")?)).ok()?;
    let worktrees = own.parent().filter(|p| p.ends_with("worktrees"))?;
    let shared = worktrees.parent()?.to_path_buf();
    let back = std::fs::canonicalize(own.join(read_small(&own.join("gitdir"))?)).ok()?;
    let common = std::fs::canonicalize(own.join(read_small(&own.join("commondir"))?)).ok()?;
    let whole = shared.join("HEAD").is_file()
        && shared.join("objects").is_dir()
        && shared.join("refs").is_dir();
    (whole && back == std::fs::canonicalize(file).ok()? && common == shared)
        .then_some(Repository { own, shared })
}

/// Makes files of one git folder read-only where they exist.
fn fix(plan: &mut Plan, git: &Path, names: &[&str]) -> Result<(), String> {
    for name in names {
        let path = git.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => plan.steps.push(Step::show(text(&path)?)),
            Ok(_) => return Err(format!("{} is not a plain file", path.display())),
            Err(_) => {}
        }
    }
    Ok(())
}

/// Makes a git folder's hooks read-only, adding an empty folder where there is none.
fn fix_hooks(plan: &mut Plan, git: &Path) -> Result<(), String> {
    let hooks = git.join("hooks");
    if std::fs::symlink_metadata(&hooks).is_err() {
        std::fs::create_dir(&hooks)
            .map_err(|e| format!("{} could not be made: {e}", hooks.display()))?;
    }
    if !std::fs::symlink_metadata(&hooks).is_ok_and(|m| m.is_dir()) {
        return Err(format!("{} is not a plain folder", hooks.display()));
    }
    plan.steps.push(Step::show(text(&hooks)?));
    Ok(())
}

/// Returns the real folders directly in a folder.
fn folders_in(path: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// Makes the settings and hooks of every submodule's git folder read-only.
fn fix_modules(plan: &mut Plan, git: &Path) -> Result<(), String> {
    let mut waiting = folders_in(&git.join("modules"));
    let mut seen = 0;
    while let Some(path) = waiting.pop() {
        seen += 1;
        if seen > MOST_MODULE_FOLDERS {
            return Err("the repository has too many submodules".to_owned());
        }
        if path.join("HEAD").is_file() {
            fix(plan, &path, &FIXED_FILES)?;
            fix_hooks(plan, &path)?;
            waiting.extend(folders_in(&path.join("modules")));
        } else {
            waiting.extend(folders_in(&path));
        }
    }
    Ok(())
}

/// Opens the folder's repository, with its settings, hooks and other worktrees read-only.
pub fn open(plan: &mut Plan, folder: &Path, home: &Path) -> Result<(), String> {
    let found = folder
        .ancestors()
        .take_while(|dir| !home.starts_with(dir))
        .map(|dir| dir.join(".git"))
        .find_map(|git| Some((std::fs::symlink_metadata(&git).ok()?, git)));
    let Some((meta, git)) = found else {
        return Ok(());
    };
    let repository = if meta.is_dir() {
        Repository {
            own: git.clone(),
            shared: git,
        }
    } else if meta.is_file() {
        plan.steps.push(Step::show(text(&git)?));
        match linked(&git) {
            Some(repository) => repository,
            None => return Ok(()),
        }
    } else {
        return Err(format!("{} is a link", git.display()));
    };
    let Repository { own, shared } = repository;
    if home.starts_with(&shared) || !shared.join("HEAD").is_file() {
        return Ok(());
    }
    if std::fs::symlink_metadata(shared.join("commondir")).is_ok() {
        return Err(format!(
            "{} sends git to another folder's settings",
            shared.join("commondir").display()
        ));
    }
    open_folder(plan, &shared)?;
    let worktrees = shared.join("worktrees");
    if std::fs::symlink_metadata(&worktrees).is_ok_and(|m| m.is_dir()) {
        open_folder(plan, &worktrees)?;
        for other in folders_in(&worktrees).into_iter().filter(|p| *p != own) {
            plan.steps.push(Step::show(text(&other)?));
        }
    }
    fix(plan, &shared, &FIXED_FILES)?;
    fix_hooks(plan, &shared)?;
    fix_modules(plan, &shared)?;
    if own != shared {
        fix(plan, &shared, &MAIN_CHECKOUT_FILES)?;
        open_folder(plan, &own)?;
        fix(plan, &own, &FIXED_FILES)?;
        fix_modules(plan, &own)?;
    }
    Ok(())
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

    fn opened(folder: &Path, home: &Path) -> Result<Plan, String> {
        let mut plan = Plan {
            bwrap: String::new(),
            folder: String::new(),
            steps: Vec::new(),
            writable: Vec::new(),
        };
        open(&mut plan, folder, home).map(|()| plan)
    }

    fn writable(plan: &Plan) -> Vec<&str> {
        plan.writable.iter().map(|w| w.path.as_str()).collect()
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        let main = root.join("main");
        std::fs::create_dir(&main).expect("dir");
        git(&main, &["init", "-q", "."]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&main, &["worktree", "add", "-q", "../side"]);
        git(&main, &["worktree", "add", "-q", "../other"]);
        (tmp, root.clone(), main)
    }

    #[test]
    fn a_linked_worktree_opens_its_repository_but_no_settings_hooks_or_other_worktree() {
        let (_tmp, root, main) = setup();
        let plan = opened(&root.join("side"), &root.join("home")).expect("plan");
        let shared = main.join(".git");
        let path = |rest: &str| shared.join(rest).to_str().expect("utf-8").to_owned();
        assert_eq!(
            writable(&plan),
            [
                shared.to_str().expect("utf-8"),
                &path("worktrees"),
                &path("worktrees/side")
            ]
        );
        for fixed in [
            "config",
            "hooks",
            "HEAD",
            "worktrees/other",
            "worktrees/side/commondir",
            "worktrees/side/gitdir",
        ] {
            assert!(plan.steps.contains(&Step::show(path(fixed))), "{fixed}");
        }
        let own = root.join("side/.git").to_str().expect("utf-8").to_owned();
        assert!(plan.steps.contains(&Step::show(own)));
    }

    #[test]
    fn a_git_file_that_is_not_led_back_to_opens_nothing() {
        let (_tmp, root, main) = setup();
        let evil = root.join("evil");
        std::fs::create_dir(&evil).expect("dir");
        for target in [
            main.join(".git/worktrees/side"),
            main.join(".git"),
            root.clone(),
        ] {
            std::fs::write(evil.join(".git"), format!("gitdir: {}\n", target.display()))
                .expect("write");
            let plan = opened(&evil, &root.join("home")).expect("plan");
            assert!(plan.writable.is_empty(), "{}", target.display());
        }
    }

    #[test]
    fn a_link_in_place_of_git_its_settings_or_hooks_is_refused() {
        let (_tmp, root, main) = setup();
        let evil = root.join("evil");
        std::fs::create_dir(&evil).expect("dir");
        std::os::unix::fs::symlink(main.join(".git"), evil.join(".git")).expect("link");
        assert!(opened(&evil, &root.join("home")).is_err());
        let hooks = main.join(".git/hooks");
        let _ = std::fs::remove_dir_all(&hooks);
        std::os::unix::fs::symlink(&root, &hooks).expect("link");
        assert!(opened(&main, &root.join("home")).is_err());
        std::fs::remove_file(&hooks).expect("unlink");
        assert!(opened(&main, &root.join("home")).is_ok());
        assert!(hooks.is_dir());
    }

    #[test]
    fn a_main_repository_sent_to_other_settings_is_refused() {
        let (_tmp, root, main) = setup();
        let head = main.join(".git/HEAD").to_str().expect("utf-8").to_owned();
        let plan = opened(&main, &root.join("home")).expect("plan");
        assert!(!plan.steps.contains(&Step::show(head)));
        std::fs::write(main.join(".git/commondir"), "../planted").expect("write");
        assert!(opened(&main, &root.join("home")).is_err());
    }

    #[test]
    fn a_repository_that_is_or_holds_the_home_folder_is_left_alone() {
        let (_tmp, _root, main) = setup();
        let folder = main.join("sub/project");
        std::fs::create_dir_all(&folder).expect("dir");
        assert!(opened(&folder, &main).expect("plan").writable.is_empty());
        let plan = opened(&folder, Path::new("/nonexistent")).expect("plan");
        assert!(!plan.writable.is_empty());
    }
}
