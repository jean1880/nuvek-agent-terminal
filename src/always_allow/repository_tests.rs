use std::os::unix::fs::{symlink, PermissionsExt};

use super::hidden_program_tests::{assert_status, installed, Place};
use super::*;

const FAR: &str = "https://example.com/a.git";

/// Returns whether a kept `git *` leaves `call` in `folder` to a card.
fn asks(place: &Place, call: &str, folder: &Path) -> bool {
    let kept = place.keep("git status", Some("git *"));
    place.unasked(&kept, call, folder).is_empty()
}

/// Makes a repository in `name` that starts the hidden program when git looks into it.
fn hostile(place: &Place, name: &str) {
    place.git(&["init", "-q", "-b", "main", name]);
    place.git(&["-C", name, "config", "remote.origin.url", FAR]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let commit = ["commit", "-q", "--allow-empty", "-m", "inner"];
    place.git(&[&["-C", name][..], &who, &commit].concat());
    let program = place.program_text();
    place.git(&["-C", name, "config", "core.fsmonitor", &program]);
}

/// Takes the program out of the settings of the repository in `name`.
fn calm(place: &Place, name: &str) {
    place.git(&["-C", name, "config", "--unset", "core.fsmonitor"]);
}

/// Writes `text` to the user's own git settings.
fn user_settings(place: &Place, text: &str) {
    std::fs::write(place.root.join("home/.gitconfig"), text).expect("settings");
}

/// A remote written where git does not look for it is not a known one.
#[test]
fn a_remote_git_never_reads_is_not_known() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.git(&["worktree", "add", "-q", "linked"]);
    let linked = place.ws.join("linked");
    let written = format!("[remote \"near\"]\n\turl = {FAR}\n");
    let own = place.ws.join(".git/worktrees/linked/config");
    std::fs::write(own, &written).expect("config");
    assert!(asks(&place, "git push near main", &linked));

    let place = Place::repository();
    std::fs::write(place.ws.join(".git/config.worktree"), &written).expect("config");
    assert!(asks(&place, "git push near main", &place.ws));
    place.config("extensions.worktreeConfig", "true");
    assert!(!asks(&place, "git push near main", &place.ws));

    let place = Place::repository();
    place.config("remote./srv/near.url", FAR);
    assert!(asks(&place, "git push /srv/near main", &place.ws));
}

/// Returns the bytes of an index entry for a submodule `name`.
fn gitlink_entry(name: &str) -> Vec<u8> {
    let mut entry = vec![0; 24];
    entry.extend(0o160_000_u32.to_be_bytes());
    entry.extend([0; 12]);
    entry.extend([0x11; 20]);
    entry.extend(u16::try_from(name.len()).expect("short").to_be_bytes());
    entry.extend(name.as_bytes());
    entry.push(0);
    entry
}

/// A submodule only a threaded read of the index reaches is found.
#[test]
fn a_submodule_behind_the_offset_table_is_checked() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    hostile(&place, "lib");
    let long = "b".repeat(200);
    place.write(&long, "");
    place.config("index.threads", "4");
    place.git(&["add", &long]);
    let index = place.ws.join(".git/index");
    let mut data = std::fs::read(&index).expect("index");
    let find = |data: &[u8], what: &[u8]| data.windows(what.len()).position(|w| w == what);
    let name = find(&data, long.as_bytes()).expect("name");
    let entry = gitlink_entry("lib");
    let at = name + 8;
    data[at..at + entry.len()].copy_from_slice(&entry);
    let table = find(&data, b"IEOT").expect("table");
    let size = u32::from_be_bytes(data[table + 4..table + 8].try_into().expect("size"));
    let last = table + 8 + size as usize - 8;
    assert_eq!(data[last + 4..last + 8], [0, 0, 0, 1], "one entry a block");
    let offset = u32::try_from(at).expect("offset").to_be_bytes();
    data[last..last + 4].copy_from_slice(&offset);
    std::fs::write(&index, data).expect("index");
    assert_status(&place, &place.ws, false, "a hidden submodule");
    assert!(place.marks("git status", &place.ws), "git finds it");
}

/// A submodule inside a folder the index holds as one entry is found.
#[test]
fn a_submodule_inside_a_sparse_folder_is_checked() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    std::fs::create_dir(place.ws.join("vendor")).expect("dir");
    place.write("vendor/f", "f");
    place.git(&["add", "vendor/f"]);
    place.git(&["commit", "-q", "-m", "plain"]);
    let plain = place.git(&["rev-parse", "HEAD:vendor"]);
    hostile(&place, "vendor/lib");
    let inner = place.git(&["-C", "vendor/lib", "rev-parse", "HEAD"]);
    let entry = format!("160000,{inner},vendor/lib");
    place.git(&["update-index", "--add", "--cacheinfo", &entry]);
    let whole = place.git(&["write-tree"]);
    let linked = place.git(&["rev-parse", &format!("{whole}:vendor")]);
    place.git(&["reset", "-q", "--hard"]);
    place.git(&["sparse-checkout", "set", "--cone", "--sparse-index"]);
    let bytes = |id: &str| -> Vec<u8> {
        let byte = |i: usize| u8::from_str_radix(&id[i..i + 2], 16).expect("hex");
        (0..id.len()).step_by(2).map(byte).collect()
    };
    let index = place.ws.join(".git/index");
    let mut data = std::fs::read(&index).expect("index");
    let old = bytes(&plain);
    let at = data.windows(20).position(|w| w == old).expect("one entry");
    assert_status(&place, &place.ws, true, "an ordinary sparse index");
    data[at..at + 20].copy_from_slice(&bytes(&linked));
    std::fs::write(&index, data).expect("index");
    if place.ws.join("vendor/lib/.git").exists() {
        assert_status(&place, &place.ws, false, "a submodule in a sparse folder");
    } else {
        panic!("the nested repository is gone");
    }
}

/// A call that checks out files asks while any nested repository is not harmless.
#[test]
fn a_checkout_checks_every_nested_repository() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", FAR);
    hostile(&place, "sub");
    calm(&place, "sub");
    place.git(&["checkout", "-q", "-b", "linked"]);
    place.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
    place.git(&["commit", "-q", "-m", "link"]);
    place.git(&["checkout", "-q", "main"]);
    let calls = [
        "git switch linked",
        "git checkout linked",
        "git stash pop",
        "git reset --hard linked",
        "git restore --source=linked .",
        "git pull",
    ];
    for call in calls {
        assert!(!asks(&place, call, &place.ws), "{call}: asks when clean");
    }
    place.git(&[
        "-C",
        "sub",
        "config",
        "core.fsmonitor",
        &place.program_text(),
    ]);
    for call in calls {
        assert!(asks(&place, call, &place.ws), "{call}");
    }
    for call in ["git status", "git diff", "git log", "git commit -m x"] {
        assert!(!asks(&place, call, &place.ws), "{call}: never looks there");
    }
    assert!(place.marks("git switch linked", &place.ws));
    assert!(asks(&place, "git status", &place.ws), "now a submodule");
}

/// A fetch asks for a nested repository only where submodules are set up.
#[test]
fn a_fetch_checks_nested_repositories_once_submodules_are_set_up() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", FAR);
    hostile(&place, "sub");
    assert!(!asks(&place, "git fetch", &place.ws));
    assert!(!asks(&place, "git push", &place.ws));
    place.config("submodule.active", "sub");
    assert!(asks(&place, "git fetch", &place.ws));
    user_settings(&place, "[push]\n\trecurseSubmodules = on-demand\n");
    assert!(asks(&place, "git push", &place.ws));
}

/// A file git writes that is a link, or shares its content, asks.
#[test]
fn a_link_where_git_writes_asks() {
    if !installed("git") {
        return;
    }
    for name in [
        "COMMIT_EDITMSG",
        "FETCH_HEAD",
        "ORIG_HEAD",
        "description",
        "logs/HEAD",
        "logs/refs/heads/main",
        "logs/refs",
        "refs/heads",
        "refs/tags",
        "info",
        "objects/pack",
        "objects/info",
        "objects/ab",
        "lfs/objects",
    ] {
        let place = Place::repository();
        place.config("remote.origin.url", FAR);
        let path = place.ws.join(".git").join(name);
        let outside = place.root.join("outside");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        if std::fs::rename(&path, &outside).is_err() {
            std::fs::write(&outside, "").expect("outside");
        }
        symlink(&outside, &path).expect("link");
        for call in ["git commit --allow-empty -m x", "git fetch", "git tag v1"] {
            assert!(asks(&place, call, &place.ws), "{call} with {name}");
        }
        if name == "COMMIT_EDITMSG" {
            place.git(&["commit", "-q", "--allow-empty", "-m", "written"]);
            let text = std::fs::read_to_string(&outside).expect("outside");
            assert!(text.contains("written"), "git writes through the link");
        }
    }
    let place = Place::repository();
    let outside = place.root.join("outside");
    let message = place.ws.join(".git/COMMIT_EDITMSG");
    std::fs::rename(&message, &outside).expect("outside");
    std::fs::hard_link(&outside, &message).expect("hard link");
    assert!(asks(&place, "git commit --allow-empty -m x", &place.ws));
}

/// Hooks that are links, and objects shared with another clone, are ordinary.
#[test]
fn ordinary_links_in_a_repository_do_not_ask() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let origin = place.ws.to_string_lossy().into_owned();
    place.git(&["clone", "-q", "--local", &origin, "clone"]);
    let hooks = place.ws.join("clone/.git/hooks");
    std::fs::create_dir_all(&hooks).expect("hooks");
    symlink("../../tools/pre-push", hooks.join("pre-push")).expect("link");
    assert_status(&place, &place.ws.join("clone"), true, "a local clone");
}

/// A `.git` that git passes over never stands in for the repository it uses.
#[test]
fn a_git_folder_git_passes_over_asks() {
    if !installed("git") {
        return;
    }
    let mut passed_over = 0;
    for head in ["ref: refs/..\n", "ref: refs/\n", "ref: refsx\n", "x\n", ""] {
        let place = Place::repository();
        let inner = place.ws.join("inner");
        let decoy = inner.join(".git");
        for folder in ["objects", "refs"] {
            std::fs::create_dir_all(decoy.join(folder)).expect("dir");
        }
        std::fs::write(decoy.join("config"), "[core]\n\tbare = false\n").expect("config");
        std::fs::write(decoy.join("HEAD"), head).expect("head");
        place.config("core.fsmonitor", &place.program_text());
        if place.marks("git status", &inner) {
            passed_over += 1;
            assert_status(&place, &inner, false, head);
        }
    }
    assert!(passed_over > 0, "git uses the outer repository");
}

/// A `.git` file that leads to a repository which does not lead back asks.
#[test]
fn a_git_file_that_borrows_a_repository_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let other = place.root.join("other");
    let other_text = other.to_string_lossy().into_owned();
    place.git(&["init", "-q", &other_text]);
    let borrowed = place.ws.join("borrowed");
    std::fs::create_dir(&borrowed).expect("dir");
    let pointer = format!("gitdir: {other_text}/.git\n");
    std::fs::write(borrowed.join(".git"), pointer).expect("pointer");
    assert!(asks(&place, "git commit --allow-empty -m x", &borrowed));

    let forged = place.ws.join("forged");
    let folder = forged.join("dir");
    std::fs::create_dir_all(&folder).expect("dir");
    std::fs::write(folder.join("HEAD"), "ref: refs/heads/main\n").expect("head");
    std::fs::write(folder.join("commondir"), format!("{other_text}/.git\n")).expect("common");
    let back = forged.join(".git");
    std::fs::write(folder.join("gitdir"), format!("{}\n", back.display())).expect("back");
    std::fs::write(&back, "gitdir: dir\n").expect("pointer");
    assert!(asks(&place, "git commit --allow-empty -m x", &forged));
}

/// The submodules a linked worktree keeps are checked too.
#[test]
fn a_linked_worktrees_own_modules_are_checked() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", FAR);
    place.git(&["worktree", "add", "-q", "linked"]);
    let linked = place.ws.join("linked");
    assert!(!asks(&place, "git fetch", &linked));
    let kept = place.ws.join(".git/worktrees/linked/modules/lib");
    let kept = kept.to_string_lossy().into_owned();
    place.git(&["init", "-q", "--bare", &kept]);
    let config = format!("{kept}/config");
    let program = place.program_text();
    place.git(&["config", "--file", &config, "remote.origin.url", FAR]);
    assert!(!asks(&place, "git fetch", &linked));
    place.git(&["config", "--file", &config, "core.sshCommand", &program]);
    assert!(asks(&place, "git fetch", &linked));
}

/// The user's own settings can make git look into submodules or run a hook the folder holds.
#[test]
fn the_users_settings_decide_what_is_looked_into() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    hostile(&place, "sub");
    calm(&place, "sub");
    place.git(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
    place.git(&["commit", "-q", "-m", "link"]);
    place.git(&[
        "-C",
        "sub",
        "config",
        "diff.external",
        &place.program_text(),
    ]);
    place.write("sub/f", "f");
    place.git(&["-C", "sub", "add", "f"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    place.git(&[&["-C", "sub"][..], &who, &["commit", "-q", "-m", "f"]].concat());
    place.git(&["add", "sub"]);
    place.git(&["commit", "-q", "-m", "moved"]);
    assert!(!asks(&place, "git log -p", &place.ws));
    user_settings(&place, "[diff]\n\tsubmodule = diff\n");
    for call in ["git log -p", "git show"] {
        assert!(place.marks(call, &place.ws), "{call}: runs it");
        assert!(asks(&place, call, &place.ws), "{call}");
    }
    calm_diff(&place);
    assert!(!asks(&place, "git log -p", &place.ws));

    let place = Place::repository();
    let hooks = place.ws.join("tools");
    std::fs::create_dir(&hooks).expect("hooks");
    std::fs::copy(place.program(), hooks.join("pre-commit")).expect("hook");
    assert!(!asks(&place, "git commit --allow-empty -m x", &place.ws));
    user_settings(&place, "[core]\n\thooksPath = tools\n");
    assert!(asks(&place, "git commit --allow-empty -m x", &place.ws));

    let mut place = Place::repository();
    let shared = place.ws.join("shared.cfg").to_string_lossy().into_owned();
    std::fs::write(&shared, "[user]\n\tname = t\n").expect("shared");
    place.set_for_all("GIT_CONFIG_GLOBAL", "/dev/null");
    assert_status(&place, &place.ws, true, "no settings of the user's");
    place.set_for_all("OTHER", "x");
    user_settings(&place, &format!("[include]\n\tpath = {shared}\n"));
    assert_status(&place, &place.ws, false, "an include of the folder's file");
    let text = format!("[core]\n\tfsmonitor = {}\n", place.program_text());
    std::fs::write(&shared, text).expect("shared");
    assert!(place.marks("git status", &place.ws));
    assert_status(&place, &place.ws, false, "settings the folder supplies");
}

/// Takes the diff program out of the settings of the repository in `sub`.
fn calm_diff(place: &Place) {
    place.git(&["-C", "sub", "config", "--unset", "diff.external"]);
}

/// A setting asks however it is spelled.
#[test]
fn a_program_asks_in_every_spelling_git_reads() {
    if !installed("git") {
        return;
    }
    for text in [
        "[core] fsmonitor = PROGRAM\n",
        "[CORE]\n\tFsMonitor = \"PROGRAM\" ; note\n",
        "[core]\n\tfsmonitor = \\\nPROGRAM\n",
        "\u{feff}[core]\n\tfsmonitor = PROGRAM\n",
        "[user]name = a\n[core]fsmonitor=PROGRAM",
        "[include]\n\tpath = more\n",
        "[user]name = a[x]\n[InClude]path = more\n",
    ] {
        let place = Place::repository();
        let config = place.ws.join(".git/config");
        let plain = std::fs::read_to_string(&config).expect("config");
        let program = place.program_text();
        let more = format!("[core]\n\tfsmonitor = {program}\n");
        std::fs::write(place.ws.join(".git/more"), more).expect("more");
        let planted = text.replace("PROGRAM", &program);
        let whole = match planted.strip_prefix('\u{feff}') {
            Some(_) => format!("{planted}{plain}"),
            None => format!("{plain}{planted}"),
        };
        std::fs::write(&config, whole).expect("config");
        assert!(place.marks("git status", &place.ws), "{text:?}");
        assert_status(&place, &place.ws, false, text);
    }
}

/// A transfer that names its remote does not depend on what branches track.
#[test]
fn a_named_remote_is_enough_whatever_a_branch_tracks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", FAR);
    place.config("branch.topic.remote", ".");
    place.config("branch.old.remote", "removed");
    for call in [
        "git fetch",
        "git pull",
        "git push",
        "git fetch origin",
        "git pull origin main",
        "git push origin main",
    ] {
        assert!(!asks(&place, call, &place.ws), "{call}");
    }
    place.config("branch.main.remote", ".");
    assert!(!asks(&place, "git push origin main", &place.ws));
    assert!(asks(&place, "git push", &place.ws));
    assert!(asks(&place, "git push removed main", &place.ws));
}

/// A message may start with a dash, and calls that destroy data or check signatures ask.
#[test]
fn a_call_is_judged_by_what_it_does() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    for call in [
        "git commit -m '- fix x'",
        "git commit -am '- fix x'",
        "git commit --message '- fix x' --amend",
        "git reflog show HEAD",
        "git reflog main",
        "git stash push -m '- wip'",
        "git log --format=%h -- signature.txt",
    ] {
        assert!(!asks(&place, call, &place.ws), "{call}");
    }
    for call in [
        "git shortlog --format %G? HEAD",
        "git log --format %G? HEAD",
        "git log --pretty %G? HEAD",
        "git commit -m -n",
        "git commit -m --no-verify",
        "git reflog expire --all",
        "git reflog delete HEAD@{0}",
        "git reflog -n 1 expire",
        "git reflog --max-count expire --all",
        "git reflog drop --all",
        "git stash clear",
        "git stash drop",
        "git stash -q drop",
        "git stash branch x",
        "git stash store x",
    ] {
        assert!(asks(&place, call, &place.ws), "{call}");
    }
}

/// No question put to git starts a program, whatever the repository it is asked in holds.
#[test]
fn asking_git_starts_nothing_a_repository_names() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    std::fs::create_dir(place.ws.join("vendor")).expect("dir");
    place.write("vendor/f", "f");
    place.git(&["add", "vendor/f"]);
    place.git(&["commit", "-q", "-m", "vendor"]);
    let tree = place.git(&["rev-parse", "HEAD:vendor"]);
    place.git(&["sparse-checkout", "set", "--cone", "--sparse-index"]);
    let object = place.ws.join(".git/objects").join(&tree[..2]);
    std::fs::remove_file(object.join(&tree[2..])).expect("object");
    let program = place.program_text();
    let hooks = place.ws.join("tools");
    std::fs::create_dir(&hooks).expect("hooks");
    for hook in [
        "post-index-change",
        "reference-transaction",
        "post-checkout",
    ] {
        std::fs::copy(place.program(), hooks.join(hook)).expect("hook");
    }
    for (key, value) in [
        ("core.repositoryFormatVersion", "1"),
        ("extensions.partialClone", "origin"),
        ("remote.origin.url", "ssh://example.com/x"),
        ("remote.origin.promisor", "true"),
        ("core.hooksPath", "tools"),
        ("alias.ls-files", "!./x"),
    ] {
        place.config(key, value);
    }
    for key in [
        "core.sshCommand",
        "core.pager",
        "core.editor",
        "core.askPass",
        "core.alternateRefsCommand",
        "pager.config",
        "pager.ls-files",
        "pager.rev-parse",
        "diff.external",
        "diff.marked.textconv",
        "filter.marked.clean",
        "filter.marked.smudge",
        "filter.marked.process",
        "credential.helper",
        "gpg.program",
        "trace2.eventTarget",
    ] {
        place.config(key, &program);
    }
    let listing = "git ls-files -s -z";
    assert!(place.marks(listing, &place.ws), "a plain call fetches");
    place.config("core.fsmonitor", &program);
    assert!(place.marks("git status", &place.ws), "a plain call runs it");
    std::fs::remove_file(place.marker()).expect("marker");
    place.write("a.txt", "changed\n");
    let env = place.variables();
    let program = PathBuf::from("/usr/bin/git");
    let mut git = git_probe::Git::new(program, &place.ws, env).expect("git");
    let file = place.ws.join(".git/config").to_string_lossy().into_owned();
    for words in [
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--show-toplevel",
        ][..],
        &[
            "config",
            "--list",
            "--show-scope",
            "--show-origin",
            "-z",
            "--includes",
        ],
        &[
            "config",
            "--list",
            "--show-scope",
            "--show-origin",
            "-z",
            "--file",
            &file,
        ],
        &["symbolic-ref", "-q", "HEAD"],
        &["ls-files", "-s", "-z"],
        &["ls-files", "-z", "--", ".lfsconfig"],
    ] {
        let told = git.told(&place.ws, words);
        assert!(!place.marker().exists(), "{words:?}");
        let whole = words[0] != "ls-files";
        assert_eq!(told.is_ok(), whole, "{words:?}: a list with a gap");
    }
    for call in ["git status", "git fetch", "git switch main", "git log"] {
        assert!(asks(&place, call, &place.ws), "{call}");
    }
    assert!(!place.marker().exists());
}

/// Git is not asked for its files where it could fetch them, whoever set that up.
#[test]
fn no_files_are_listed_where_git_could_fetch_them() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    std::fs::create_dir(place.ws.join("vendor")).expect("dir");
    place.write("vendor/f", "f");
    place.git(&["add", "vendor/f"]);
    place.git(&["commit", "-q", "-m", "vendor"]);
    let tree = place.git(&["rev-parse", "HEAD:vendor"]);
    place.git(&["sparse-checkout", "set", "--cone", "--sparse-index"]);
    let object = place.ws.join(".git/objects").join(&tree[..2]);
    std::fs::remove_file(object.join(&tree[2..])).expect("object");
    place.config("remote.origin.url", FAR);
    let argv = ["git", "status"].map(str::to_owned);
    let folder = place.ws.to_string_lossy().into_owned();
    let refused = || {
        let env = place.variables();
        let proof = git_settings::prove(&argv, Some(&folder), &place.ws, env, env);
        proof.expect_err("a missing folder").0
    };
    let listed = refused();
    assert_ne!(listed, git_settings::RISKY_SETTING, "the list is asked for");
    for (key, value) in [
        ("promisor", "true"),
        ("promisor", "false"),
        ("partialCloneFilter", "blob:none"),
    ] {
        user_settings(&place, &format!("[remote \"origin\"]\n\t{key} = {value}\n"));
        assert_eq!(refused(), git_settings::RISKY_SETTING, "the user's {key}");
    }
    user_settings(&place, "");
    for (key, value) in [
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialCloneFilter", "blob:none"),
        ("extensions.partialClone", "origin"),
    ] {
        place.config("core.repositoryFormatVersion", "1");
        place.config(key, value);
        assert_eq!(refused(), git_settings::RISKY_SETTING, "{key}");
        place.git(&["config", "--unset", key]);
    }
    assert_eq!(refused(), listed);
}

/// Settings that make git pick another program for a kept call are never trusted.
#[test]
fn a_git_the_folder_supplies_asks() {
    if !installed("git") {
        return;
    }
    let mut place = Place::repository();
    let bin = place.ws.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let planted = bin.join("git");
    std::fs::copy(place.program(), &planted).expect("git");
    std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755)).expect("mode");
    let path = std::env::var("PATH").expect("path");
    assert!(!asks(&place, "git status", &place.ws));
    let _ = std::fs::remove_file(place.marker());
    for first in [bin.to_string_lossy().into_owned(), "bin".to_owned()] {
        place.set_for_all("PATH", &format!("{first}:{path}"));
        assert!(asks(&place, "git status", &place.ws), "{first}");
    }
    assert!(!place.marker().exists(), "the check never starts it");
}

/// A program that is not the system's git is never started to prepare a card.
#[test]
fn a_git_the_system_does_not_own_is_never_started() {
    let mut place = Place::repository();
    let elsewhere = place.root.join("elsewhere");
    let empty = place.root.join("empty");
    for folder in [&elsewhere, &empty] {
        std::fs::create_dir(folder).expect("folder");
    }
    let planted = elsewhere.join("git");
    std::fs::copy(place.program(), &planted).expect("git");
    let named = planted.to_string_lossy().into_owned();
    let path = std::env::var("PATH").expect("path");
    let folders = [place.ws.clone(), empty];
    for spelled in [named.as_str(), "git"] {
        if spelled == "git" {
            place.set_for_all("PATH", &format!("{}:{path}", elsewhere.display()));
        }
        let first = format!("{spelled} status");
        let kept = place.keep(&first, Some(&format!("{spelled} *")));
        for folder in &folders {
            for call in ["status", "--version", "log -1", "commit -m x"] {
                let call = format!("{spelled} {call}");
                let unasked = place.unasked(&kept, &call, folder);
                assert!(!place.marker().exists(), "{call} started it");
                assert!(unasked.is_empty(), "{call}: {unasked:?}");
            }
        }
    }
}

/// A setting of the user's own that leads into the project asks.
#[test]
fn a_users_setting_that_leads_into_the_project_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let monitor = place.ws.join(".git/hooks/fsm");
    std::fs::create_dir_all(place.ws.join(".git/hooks")).expect("hooks");
    std::fs::copy(place.program(), &monitor).expect("monitor");
    for value in [".git/hooks/fsm", monitor.to_string_lossy().as_ref()] {
        user_settings(&place, &format!("[core]\n\tfsmonitor = {value}\n"));
        assert!(place.marks("git status", &place.ws), "{value}: runs it");
        assert_status(&place, &place.ws, false, value);
    }
    for (section, line) in [
        ("core", "pager = ./x"),
        ("core", "editor = .git/x"),
        ("core", "sshCommand = sh x"),
        ("core", "askPass = x"),
        ("core", "attributesFile = x"),
        ("core", "excludesFile = x"),
        ("credential", "helper = !./x"),
        ("gpg", "program = ./x"),
        ("diff \"marked\"", "textconv = ./x"),
        ("merge \"m\"", "driver = ./x %A"),
        ("filter \"marked\"", "clean = ./x"),
        ("init", "templateDir = x"),
        ("alias", "status = !./x"),
    ] {
        user_settings(&place, &format!("[{section}]\n\t{line}\n"));
        assert_status(&place, &place.ws, false, line);
    }
    let ordinary = "[core]\n\tpager = cat\n\texcludesFile = ~/.ignore\n\tfsmonitor = true\n\
                    [filter \"x\"]\n\tclean = cat -- %f\n[alias]\n\tst = !f() { x; }; f\n\
                    [credential]\n\thelper = cache --timeout=9\n[include]\n\tpath = more\n";
    user_settings(&place, ordinary);
    assert_status(&place, &place.ws, true, "ordinary settings of the user's");
}

/// A folder that cannot be listed may hide a repository, so it asks.
#[test]
fn a_folder_that_cannot_be_listed_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    std::fs::create_dir(place.ws.join("d")).expect("dir");
    hostile(&place, "d/sub");
    calm(&place, "d/sub");
    place.git(&["checkout", "-q", "-b", "linked"]);
    place.git(&["-c", "advice.addEmbeddedRepo=false", "add", "d/sub"]);
    place.git(&["commit", "-q", "-m", "link"]);
    place.git(&[
        "-C",
        "d/sub",
        "config",
        "core.fsmonitor",
        &place.program_text(),
    ]);
    let mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(place.ws.join("d"), mode).expect("mode");
    };
    mode(0o111);
    let closed = std::fs::read_dir(place.ws.join("d")).is_err();
    let calls = ["git switch main", "git checkout main", "git stash"];
    let asked: Vec<_> = calls.map(|call| asks(&place, call, &place.ws)).into();
    let ran = place.marks("git status", &place.ws);
    mode(0o755);
    if closed {
        assert!(ran, "git finds it");
        assert_eq!(asked, [true, true, true]);
    }
}

/// A kept submodule that takes its settings from elsewhere, or hides another, asks.
#[test]
fn a_kept_submodule_that_leads_elsewhere_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", FAR);
    user_settings(&place, "[submodule]\n\trecurse = true\n");
    let calls = ["git fetch origin", "git switch main", "git pull"];
    let kept = place.ws.join(".git/modules/sub");
    let text = kept.to_string_lossy().into_owned();
    place.git(&["init", "-q", "--bare", &text]);
    place.git(&["-C", &text, "config", "remote.origin.url", FAR]);
    for call in calls {
        assert!(!asks(&place, call, &place.ws), "{call}: asks when clean");
    }
    for name in ["commondir", "gitdir"] {
        let elsewhere = place.ws.join("plain");
        std::fs::create_dir_all(&elsewhere).expect("plain");
        let config = format!("[core]\n\tfsmonitor = {}\n", place.program_text());
        std::fs::write(elsewhere.join("config"), config).expect("config");
        let pointer = format!("{}\n", elsewhere.display());
        std::fs::write(kept.join(name), pointer).expect("pointer");
        for call in calls {
            assert!(asks(&place, call, &place.ws), "{call} with {name}");
        }
        std::fs::remove_file(kept.join(name)).expect("pointer");
    }
    for name in ["other", "hooks/other", "objects/ab"] {
        let hidden = kept.join(name);
        place.git(&["init", "-q", "--bare", &hidden.to_string_lossy()]);
        for call in calls {
            assert!(asks(&place, call, &place.ws), "{call} with {name}");
        }
        std::fs::remove_dir_all(&hidden).expect("hidden");
    }
    for call in calls {
        assert!(!asks(&place, call, &place.ws), "{call}: asks when clean");
    }
    let lender = place.root.join("lender/.git/objects");
    let borrows = place.ws.join(".git/objects/info/alternates");
    std::fs::write(&borrows, format!("{}\n", lender.display())).expect("alternates");
    std::fs::create_dir_all(&lender).expect("lender");
    assert!(asks(&place, "git fetch origin", &place.ws), "a lender");
    assert_status(&place, &place.ws, true, "a lender is no matter here");
}

/// Variables that lead git to other settings than the app's own ask.
#[test]
fn variables_that_differ_from_the_apps_own_ask() {
    if !installed("git") {
        return;
    }
    let mut place = Place::repository();
    let home = place.root.join("home2");
    std::fs::create_dir_all(home.join("git")).expect("home");
    let hostile = format!("[core]\n\tfsmonitor = {}\n", place.program_text());
    std::fs::write(home.join(".gitconfig"), &hostile).expect("settings");
    std::fs::write(home.join("git/config"), &hostile).expect("settings");
    let home = home.to_string_lossy().into_owned();
    for (name, value) in [
        ("HOME", home.as_str()),
        ("XDG_CONFIG_HOME", &home),
        ("LD_PRELOAD", "/nowhere/x.so"),
        ("PAGER", "./x"),
        ("EDITOR", "./x"),
        ("VISUAL", "./x"),
        ("SSH_ASKPASS", "./x"),
    ] {
        place.set(name, value);
        assert_status(&place, &place.ws, false, name);
    }
    place.set_for_all("OTHER", "x");
    assert_status(&place, &place.ws, true, "the app's own");
    for name in ["PAGER", "EDITOR", "VISUAL"] {
        place.set_for_all(name, "./x");
        assert_status(&place, &place.ws, false, name);
        place.set_for_all(name, "cat");
        assert_status(&place, &place.ws, true, name);
    }
}

/// Plain settings, a plain rebase and a linked parent folder are ordinary.
#[test]
fn ordinary_ways_to_use_git_do_not_ask() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    for (key, value) in [
        ("remote.origin.url", FAR),
        ("diff.algorithm", "histogram"),
        ("rerere.enabled", "true"),
        ("status.showUntrackedFiles", "all"),
        ("commit.gpgSign", "false"),
        ("log.date", "iso"),
    ] {
        place.config(key, value);
    }
    for call in [
        "git status",
        "git pull --rebase",
        "git pull --rebase=merges origin main",
        "git pull --rebase=true",
        "git pull --rebase=false",
    ] {
        assert!(!asks(&place, call, &place.ws), "{call}");
    }
    for value in ["true", "yes"] {
        place.config("commit.gpgSign", value);
        assert_status(&place, &place.ws, false, "signing starts a program");
    }
    place.config("commit.gpgSign", "false");
    symlink(&place.ws, place.root.join("way")).expect("link");
    let through = place.root.join("way/linked");
    place.git(&["worktree", "add", "-q", &through.to_string_lossy()]);
    let linked = place.ws.join("linked");
    let pointer = std::fs::read_to_string(linked.join(".git")).expect("pointer");
    let way = pointer.replace(
        &*place.ws.to_string_lossy(),
        &place.root.join("way").to_string_lossy(),
    );
    std::fs::write(linked.join(".git"), way).expect("pointer");
    for folder in [&linked, &through] {
        assert_status(&place, folder, true, "through a linked parent");
    }
}

/// A program in any folder of the project asks, however little of it the thread works in.
#[test]
fn a_program_anywhere_in_the_project_asks() {
    if !installed("git") {
        return;
    }
    let mut place = Place::repository();
    let top = place.ws.clone();
    let bin = top.join("bin");
    for folder in [&bin, &top.join("sub")] {
        std::fs::create_dir(folder).expect("folder");
    }
    std::fs::copy(place.program(), bin.join("ssh")).expect("ssh");
    let linked = place.root.join("linked");
    place.git(&["worktree", "add", "-q", &linked.to_string_lossy()]);
    let nested = top.join("nested");
    place.git(&["init", "-q", "nested"]);
    let path = std::env::var("PATH").expect("path");
    let searched = format!("{}:{path}", bin.display());
    let planted = bin.join("ssh").to_string_lossy().into_owned();
    for folder in [top.join("sub"), linked, nested] {
        place.ws = folder.clone();
        place.set_for_all("OTHER", "x");
        user_settings(&place, "");
        let why = folder.display().to_string();
        assert_status(&place, &folder, true, &why);
        place.set_for_all("PATH", &searched);
        assert_status(&place, &folder, false, &format!("{why}: search path"));
        place.set_for_all("PAGER", &planted);
        assert_status(&place, &folder, false, &format!("{why}: a variable"));
        place.set_for_all("OTHER", "x");
        user_settings(&place, &format!("[core]\n\tsshCommand = {planted}\n"));
        assert_status(&place, &folder, false, &format!("{why}: a setting"));
    }
}

/// Settings people really keep do not ask, and one nobody knows does.
#[test]
fn only_known_settings_of_the_users_pass() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let ordinary = "[user]\n\tname = t\n\temail = t@example.com\n\tsigningKey = ABC\n\
        [init]\n\tdefaultBranch = main\n\
        [core]\n\tpager = cat | cat -u\n\teditor = cat\n\tautocrlf = input\n\twhitespace = fix\n\
        \tcommentChar = auto\n\tuntrackedCache = true\n\
        [color]\n\tui = auto\n[color \"diff\"]\n\tmeta = yellow bold\n\
        [column]\n\tui = auto\n[advice]\n\tdetachedHead = false\n\
        [pretty]\n\tline = %h %s\n[format]\n\tpretty = oneline\n[log]\n\tdate = iso\n\
        [diff]\n\talgorithm = histogram\n\tcolorMoved = plain\n\ttool = meld\n\
        [difftool \"meld\"]\n\tcmd = meld \"$LOCAL\" \"$REMOTE\"\n\
        [merge]\n\tconflictStyle = zdiff3\n\ttool = meld\n\
        [rebase]\n\tautoSquash = true\n\tautoStash = true\n\tupdateRefs = true\n\
        [pull]\n\trebase = true\n[push]\n\tdefault = simple\n\tautoSetupRemote = true\n\
        [fetch]\n\tprune = true\n\tall = true\n[branch]\n\tsort = -committerdate\n\
        [tag]\n\tsort = version:refname\n[status]\n\tshowUntrackedFiles = all\n\
        [commit]\n\tverbose = true\n[rerere]\n\tenabled = true\n[help]\n\tautocorrect = prompt\n\
        [delta]\n\tnavigate = true\n\tfeatures = side-by-side\n[delta \"x\"]\n\tdark = true\n\
        [github]\n\tuser = t\n[credential]\n\thelper = cache\n[protocol]\n\tversion = 2\n\
        [safe]\n\tdirectory = *\n[http]\n\tpostBuffer = 1\n[gpg]\n\tformat = ssh\n";
    user_settings(&place, ordinary);
    assert_status(&place, &place.ws, true, "an ordinary setup");
    for unknown in [
        "[made]\n\tup = x\n",
        "[core]\n\tmadeUp = x\n",
        "[made \"up\"]\n\tcommand = cat\n",
        "[remote \"origin\"]\n\tvcs = x\n",
        "[protocol \"ext\"]\n\tallow = always\n",
        "[pull]\n\trebase = i\n",
        "[delta]\n\tpager = ./x\n",
    ] {
        user_settings(&place, unknown);
        assert_status(&place, &place.ws, false, unknown);
    }
}

/// A repository that has a pull open an editor, or clone from nearby, asks.
#[test]
fn a_pull_that_would_do_more_than_pull_asks() {
    if !installed("git") {
        return;
    }
    for (key, value, covered) in [
        ("pull.rebase", "true", true),
        ("pull.rebase", "merges", true),
        ("pull.rebase", "interactive", false),
        ("pull.rebase", "i", false),
        ("branch.main.rebase", "false", true),
        ("branch.main.rebase", "interactive", false),
        ("branch.main.rebase", "i", false),
        ("submodule.x.url", FAR, true),
        ("submodule.x.url", "/srv/x", false),
        ("submodule.x.url", "../x", false),
        ("submodule.x.url", "file:///srv/x", false),
    ] {
        let place = Place::repository();
        place.config("remote.origin.url", FAR);
        place.config(key, value);
        let asked = asks(&place, "git pull", &place.ws);
        assert_eq!(!asked, covered, "{key} = {value}");
    }
}

/// A setting of the user's that turns the repository's own text into instructions asks.
#[test]
fn a_users_setting_that_runs_the_repositorys_text_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    for (text, covered) in [
        ("[rebase]\n\tautoSquash = true\n", true),
        ("[rebase]\n\tinstructionFormat = %B\n", false),
        ("[credential]\n\tprotectProtocol = false\n", false),
        (
            "[credential \"https://example.com\"]\n\tprotectProtocol = false\n",
            false,
        ),
        ("[filter \"x\"]\n\tclean = cat -- %f\n", true),
        ("[filter \"x\"]\n\tclean = cat --name=%f\n", false),
        ("[filter \"x\"]\n\tclean = cat -p %f\n", false),
        ("[filter \"x\"]\n\tclean = cat -v -- a %f\n", true),
        ("[filter \"x\"]\n\tclean = cat %f\n", false),
        ("[filter \"x\"]\n\tclean = cat -- '%f'\n", false),
        ("[filter \"x\"]\n\tsmudge = \"cat -- \\\"%f\\\"\"\n", false),
        ("[merge \"x\"]\n\tdriver = cat %O %A %B -p %P\n", false),
        ("[merge \"x\"]\n\tdriver = cat %O %A %B -- %P\n", true),
        ("[merge \"x\"]\n\tdriver = cat %O %A %B '%P'\n", false),
        ("[pull]\n\ttwohead = ort resolve\n", true),
        ("[pull]\n\ttwohead = mine\n", false),
        ("[pull]\n\toctopus = octopus\n", true),
        ("[pull]\n\toctopus = octopus mine\n", false),
        ("[merge \"x\"]\n\trecursive = binary\n", true),
        ("[merge \"x\"]\n\trecursive = mine\n", false),
    ] {
        user_settings(&place, text);
        assert_status(&place, &place.ws, covered, text);
    }
}

/// Each setting of the user's that names a file asks when the file is one of the project.
#[test]
fn a_users_setting_that_reads_a_file_of_the_project_asks() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    let ours = place.ws.join("not-there-yet");
    for (section, key) in [
        ("blame", "ignoreRevsFile"),
        ("diff", "orderFile"),
        ("mailmap", "file"),
        ("fsck", "skipList"),
        ("http", "pinnedPubkey"),
    ] {
        for (value, covered) in [
            ("~/kept", true),
            ("not-there-yet", false),
            (ours.to_string_lossy().as_ref(), false),
        ] {
            user_settings(&place, &format!("[{section}]\n\t{key} = {value}\n"));
            assert_status(&place, &place.ws, covered, &format!("{key} = {value}"));
        }
    }
    user_settings(
        &place,
        "[http]\n\tpinnedPubkey = \"sha256//a=;sha256//b=\"\n",
    );
    assert_status(&place, &place.ws, true, "keys written out");
}

/// An address counts as what the user's settings turn it into.
#[test]
fn an_address_is_judged_as_git_rewrites_it() {
    if !installed("git") {
        return;
    }
    let rewrite =
        |base: &str, key: &str, from: &str| format!("[url \"{base}\"]\n\t{key} = {from}\n");
    let hub = "https://example.com/";
    let short = rewrite("gh:", "insteadOf", hub);
    let pushed = rewrite("gh:", "pushInsteadOf", hub);
    let file = rewrite("file:", "insteadOf", hub);
    let ssh = rewrite("git@example.com:", "insteadOf", hub);
    let longer = format!(
        "{short}{}",
        rewrite("git@example.com:", "insteadOf", "https://")
    );
    for (settings, address, covered) in [
        (&short, "https://example.com/a.git", true),
        (&short, "https://example.com/:a", false),
        (&short, "https://example.com/", false),
        (&pushed, "https://example.com/:a", false),
        (&file, "https://example.com////srv/a", false),
        (&ssh, "https://example.com/a.git", true),
        (&ssh, "https://example.com/-oProxyCommand=x", false),
        (&longer, "https://example.com/:a", false),
        (&short, "https://other.example/:a", true),
    ] {
        for key in ["remote.origin.url", "submodule.x.url"] {
            let place = Place::repository();
            place.config("remote.origin.url", FAR);
            place.config(key, address);
            user_settings(&place, settings);
            for call in ["git pull", "git push"] {
                let asked = asks(&place, call, &place.ws);
                assert_eq!(!asked, covered, "{call}, {key} = {address}: {settings}");
            }
            assert_status(&place, &place.ws, true, "nothing is transferred");
        }
    }
    let place = Place::repository();
    place.config("remote.origin.url", "https://example.com/:a");
    user_settings(&place, &short);
    let told = place.git(&["remote", "get-url", "origin"]);
    assert_eq!(told, "gh::a", "what git makes of it");
}

/// A repository's own Git LFS settings ask before files are checked out through the filter.
#[test]
fn a_repository_that_sets_up_lfs_asks_before_a_checkout() {
    if !installed("git") {
        return;
    }
    let place = Place::repository();
    place.config("remote.origin.url", FAR);
    let tool = place.root.join("home/git-lfs");
    std::fs::copy(place.program(), &tool).expect("tool");
    let filter = format!(
        "[filter \"lfs\"]\n\tsmudge = {0} smudge -- %f\n\tprocess = {0} filter-process\n",
        tool.display()
    );
    let calls = ["git switch main", "git pull", "git restore ."];
    let judged = |covered: bool, why: &str| {
        for call in calls {
            assert_eq!(!asks(&place, call, &place.ws), covered, "{call}: {why}");
        }
        assert!(!asks(&place, "git log", &place.ws), "{why}");
    };
    user_settings(&place, &filter);
    judged(true, "no settings of its own");
    place.write(".lfsconfig", "[lfs]\n\turl = https://example.org/x\n");
    judged(false, "in the folder");
    place.git(&["add", ".lfsconfig"]);
    std::fs::remove_file(place.ws.join(".lfsconfig")).expect("gone");
    judged(false, "in the index");
    user_settings(&place, "");
    judged(true, "no filter");
}

/// An `rg` that is, or leads to, a program of the project asks, and so does an unclear file name.
#[test]
fn an_rg_that_leads_into_the_project_asks() {
    let mut place = Place::repository();
    let ws = place.ws.clone();
    let kept = place.keep("rg one a.txt", Some("rg *"));
    let bin = place.root.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("path"));
    place.set_for_all("PATH", &path);
    assert!(!place.unasked(&kept, "rg one a.txt", &ws).is_empty());
    let ours = ws.join("tool");
    std::fs::copy(place.program(), &ours).expect("tool");
    symlink(&ours, bin.join("rg")).expect("link");
    assert!(place.unasked(&kept, "rg one a.txt", &ws).is_empty());

    let rc = place.root.join("rc\u{FFFD}");
    std::fs::write(&rc, "--smart-case\n").expect("rc");
    place.set("RIPGREP_CONFIG_PATH", &rc.to_string_lossy());
    let asked = place.unasked(&kept, "rg one a.txt", &ws).is_empty();
    assert!(asked, "the bytes behind it are lost");
    let path = std::env::var("PATH").expect("path");
    place.set_for_all("PATH", &format!("{path}:/no/\u{FFFD}"));
    assert!(place.unasked(&kept, "rg one a.txt", &ws).is_empty());
}
