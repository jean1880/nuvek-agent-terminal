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

    let place = Place::repository();
    let shared = place.ws.join("shared.cfg").to_string_lossy().into_owned();
    std::fs::write(&shared, "[user]\n\tname = t\n").expect("shared");
    user_settings(&place, &format!("[include]\n\tpath = {shared}\n"));
    assert_status(&place, &place.ws, true, "harmless settings in the folder");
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
    let mut git = git_probe::Git::find("git", &place.ws, Path::new("/nowhere"), env).expect("git");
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
    ] {
        let answer = git.ask(&place.ws, words).expect("an answer");
        assert!(!place.marker().exists(), "{words:?}");
        assert_eq!(answer.code == Some(0), words[0] != "ls-files", "{words:?}");
    }
    for call in ["git status", "git fetch", "git switch main", "git log"] {
        assert!(asks(&place, call, &place.ws), "{call}");
    }
    assert!(!place.marker().exists());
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
        place.set("PATH", &format!("{first}:{path}"));
        assert!(asks(&place, "git status", &place.ws), "{first}");
    }
    assert!(!place.marker().exists(), "the check never starts it");
}
