use std::io::Read;
use std::path::{Component, Path, PathBuf};

use agent_core::review::{locate, Checked, Unchecked};

pub const MAX_BYTES: u64 = crate::filediff::MAX_FILE_BYTES;

/// One new-side comment to look for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckAsk {
    pub path: String,
    pub start: u32,
    pub end: u32,
    pub quoted: Vec<String>,
    pub from_card: bool,
}

/// The canonical root of the repository `dir` is in, or `None`. Runs git.
pub fn toplevel(dir: &Path) -> Option<PathBuf> {
    crate::git::discover(dir)
        .ok()
        .flatten()
        .and_then(|repo| repo.toplevel.canonicalize().ok())
}

/// `rel` as plain components only: no root, no `..`, no `.` (which a repository path never has).
fn plain(rel: &str) -> Option<&Path> {
    let path = Path::new(rel);
    (!rel.is_empty()
        && !rel.contains('\0')
        && path.components().all(|c| matches!(c, Component::Normal(_))))
    .then_some(path)
}

/// A card's file, named by its header from `root` (the repository its diff was taken in), as a
/// path from `top` (the repository the thread's review names files from); `None` when it is not
/// in that repository.
pub fn repo_path(top: &Path, root: &Path, rel: &str) -> Option<String> {
    let abs = root.join(plain(rel)?);
    let rel = abs.strip_prefix(top).ok()?;
    let text = rel.to_str()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// The nearest ancestor of `path` that exists, canonical.
fn nearest_existing(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|a| a.canonicalize().ok())
}

fn open_err(err: std::io::Error) -> Unchecked {
    if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
        Unchecked::Outside
    } else {
        Unchecked::Unreadable
    }
}

/// Opens `target_abs` (already resolved inside canonical `folder`), walking every component from
/// `/` and then below `folder` with `O_NOFOLLOW` so a folder swapped for a link between the check
/// and the open fails instead of reading outside `folder`.
fn open_resolved_inside(folder: &Path, target_abs: &Path) -> Result<std::fs::File, Unchecked> {
    let rel = target_abs
        .strip_prefix(folder)
        .map_err(|_| Unchecked::Outside)?;
    let root_cstr = std::ffi::CString::new("/").map_err(|_| Unchecked::Outside)?;
    let root_fd =
        crate::local_tools::open_at(None, &root_cstr, libc::O_DIRECTORY | libc::O_PATH, 0)
            .map_err(|_| Unchecked::Unreadable)?;
    let folder_rel = folder.strip_prefix("/").map_err(|_| Unchecked::Outside)?;
    let base_fd =
        crate::local_tools::open_below(root_fd, folder_rel, libc::O_DIRECTORY | libc::O_PATH)
            .map_err(open_err)?;
    let fd = crate::local_tools::open_below(base_fd, rel, libc::O_RDONLY | libc::O_NONBLOCK)
        .map_err(open_err)?;
    Ok(std::fs::File::from(fd))
}

/// The working text of `rel` (from `top`), when the thread may read it: `Ok(None)` when it is
/// not there.
fn read_text(folder: &Path, top: &Path, rel: &str) -> Result<Option<String>, Unchecked> {
    read_text_with(folder, top, rel, || {})
}

fn read_text_with(
    folder: &Path,
    top: &Path,
    rel: &str,
    before_open: impl FnOnce(),
) -> Result<Option<String>, Unchecked> {
    let rel = plain(rel).ok_or(Unchecked::Outside)?;
    let folder = folder.canonicalize().map_err(|_| Unchecked::Unreadable)?;
    let abs = top.join(rel);
    let target = match crate::editor::resolve_target(&folder, &abs.to_string_lossy()) {
        Ok(target) => target,
        Err(_) if std::fs::symlink_metadata(&abs).is_err() => {
            return match nearest_existing(&abs) {
                Some(at) if at.starts_with(&folder) => Ok(None),
                _ => Err(Unchecked::Outside),
            };
        }
        Err(_) => {
            return match abs.parent().and_then(|p| p.canonicalize().ok()) {
                Some(parent) if parent.starts_with(&folder) => Err(Unchecked::Unreadable),
                _ => Err(Unchecked::Outside),
            };
        }
    };
    if !target.inside {
        return Err(Unchecked::Outside);
    }
    before_open();
    let file = open_resolved_inside(&folder, &target.abs)?;
    let meta = file.metadata().map_err(|_| Unchecked::Unreadable)?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(Unchecked::Unreadable);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Unchecked::Unreadable)?;
    if bytes.len() as u64 > MAX_BYTES || crate::filediff::is_binary(&bytes) {
        return Err(Unchecked::Unreadable);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| Unchecked::Unreadable)
}

/// Where each of `asks` is in its working file, in order. `folder` is the thread's folder,
/// `top` the root of the repository the paths are named from (`None`: there is none, and
/// nothing is checked).
pub fn check(folder: &Path, top: Option<&Path>, asks: &[CheckAsk]) -> Vec<Checked> {
    check_in(folder, top, top, asks)
}

/// Like [`check`], when card comments (`from_card: true`) and Changes-panel comments (`from_card:
/// false`) may be named from different roots (e.g. a thread in a parent folder holding several
/// repositories: cards name from `folder`, while the panel may show one child repository).
pub fn check_in(
    folder: &Path,
    panel_top: Option<&Path>,
    card_top: Option<&Path>,
    asks: &[CheckAsk],
) -> Vec<Checked> {
    let mut read: std::collections::HashMap<(bool, &str), Result<Option<String>, Unchecked>> =
        std::collections::HashMap::new();
    asks.iter()
        .map(|ask| {
            let Some(top) = (if ask.from_card { card_top } else { panel_top }) else {
                return Checked::Unchecked(Unchecked::NoRepository);
            };
            let text = read
                .entry((ask.from_card, ask.path.as_str()))
                .or_insert_with(|| read_text(folder, top, &ask.path));
            match text {
                Ok(Some(text)) => locate(text, ask.start, ask.end, &ask.quoted),
                Ok(None) => Checked::Gone,
                Err(why) => Checked::Unchecked(*why),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn ask(path: &str, start: u32, quoted: &[&str]) -> CheckAsk {
        CheckAsk {
            path: path.into(),
            start,
            end: start + quoted.len() as u32 - 1,
            quoted: quoted.iter().map(|s| (*s).to_owned()).collect(),
            from_card: false,
        }
    }

    /// A repository root with the thread's folder `sub` in it, and a folder beside the root.
    fn tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tmp");
        let top = tmp.path().join("repo");
        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).expect("dirs");
        std::fs::create_dir_all(tmp.path().join("elsewhere")).expect("dirs");
        let top = top.canonicalize().expect("canon");
        let sub = sub.canonicalize().expect("canon");
        (tmp, top, sub)
    }

    #[test]
    fn a_comment_is_found_where_it_is_moved_or_gone_in_the_working_file() {
        let (_tmp, top, sub) = tree();
        std::fs::write(sub.join("a.rs"), "one\ntwo\nthree\n").expect("write");
        std::fs::write(sub.join("b.rs"), "x\nx\nnew\nlater\n").expect("write");
        let asks = [
            ask("sub/a.rs", 2, &[" two", "+three"]),
            ask("sub/b.rs", 1, &["+new", " later"]),
            ask("sub/a.rs", 1, &["+not there"]),
            ask("sub/deleted.rs", 1, &["+x"]),
            ask("sub/gone/deep.rs", 1, &["+x"]),
        ];
        assert_eq!(
            check(&sub, Some(&top), &asks),
            vec![
                Checked::Exact,
                Checked::Moved { start: 3, end: 4 },
                Checked::Gone,
                Checked::Gone,
                Checked::Gone,
            ]
        );
        assert_eq!(
            check(&sub, None, &asks[..1]),
            vec![Checked::Unchecked(Unchecked::NoRepository)]
        );
    }

    #[test]
    fn a_file_outside_the_threads_folder_is_never_read() {
        let (tmp, top, sub) = tree();
        std::fs::write(top.join("root.rs"), "x\n").expect("write");
        let outside = tmp.path().join("elsewhere");
        std::fs::write(outside.join("secret.rs"), "x\n").expect("write");
        symlink(outside.join("secret.rs"), sub.join("link.rs")).expect("link");
        symlink(&outside, sub.join("out")).expect("link");
        std::fs::write(sub.join("real.rs"), "x\n").expect("write");
        symlink(sub.join("real.rs"), sub.join("alias.rs")).expect("link");
        let asks = [
            ask("root.rs", 1, &["+x"]),
            ask("sub/link.rs", 1, &["+x"]),
            ask("sub/out/secret.rs", 1, &["+x"]),
            ask("sub/out/missing.rs", 1, &["+x"]),
            ask("../elsewhere/secret.rs", 1, &["+x"]),
            ask("/etc/passwd", 1, &["+x"]),
            ask("sub/alias.rs", 1, &["+x"]),
        ];
        let outside = Checked::Unchecked(Unchecked::Outside);
        assert_eq!(
            check(&sub, Some(&top), &asks),
            vec![
                outside,
                outside,
                outside,
                outside,
                outside,
                outside,
                Checked::Exact
            ]
        );
    }

    #[test]
    fn only_a_regular_text_file_of_bounded_size_is_read() {
        let (_tmp, top, sub) = tree();
        std::fs::write(sub.join("bin.dat"), b"x\0y\n").expect("write");
        std::fs::write(sub.join("latin.txt"), b"caf\xe9\n").expect("write");
        std::fs::create_dir(sub.join("dir")).expect("dir");
        let pipe = sub.join("pipe");
        let c = std::ffi::CString::new(pipe.to_string_lossy().as_bytes()).expect("path");
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let big = sub.join("big.txt");
        let file = std::fs::File::create(&big).expect("big");
        file.set_len(MAX_BYTES + 1).expect("size");
        let asks = [
            ask("sub/bin.dat", 1, &["+x"]),
            ask("sub/latin.txt", 1, &["+x"]),
            ask("sub/dir", 1, &["+x"]),
            ask("sub/pipe", 1, &["+x"]),
            ask("sub/big.txt", 1, &["+x"]),
        ];
        let unreadable = Checked::Unchecked(Unchecked::Unreadable);
        assert_eq!(
            check(&sub, Some(&top), &asks),
            vec![unreadable, unreadable, unreadable, unreadable, unreadable,]
        );
    }

    #[test]
    fn a_cards_path_is_named_from_the_threads_repository() {
        let top = Path::new("/r");
        assert_eq!(
            repo_path(top, Path::new("/r"), "src/a.rs").as_deref(),
            Some("src/a.rs")
        );
        assert_eq!(
            repo_path(top, Path::new("/r/vendor/x"), "a.rs").as_deref(),
            Some("vendor/x/a.rs")
        );
        assert_eq!(repo_path(top, Path::new("/other"), "a.rs"), None);
        assert_eq!(repo_path(top, Path::new("/r"), "../a.rs"), None);
        assert_eq!(repo_path(top, Path::new("/r"), "/etc/passwd"), None);
        assert_eq!(repo_path(top, Path::new("/r"), ""), None);
    }

    #[test]
    fn a_folder_swapped_for_a_link_after_check_is_refused() {
        let (tmp, top, sub) = tree();
        let dir = sub.join("pkg");
        std::fs::create_dir(&dir).expect("dir");
        std::fs::write(dir.join("a.rs"), "x\n").expect("write");
        let outside = tmp.path().join("elsewhere");
        std::fs::write(outside.join("a.rs"), "secret\n").expect("write");
        let outcome = read_text_with(&sub, &top, "sub/pkg/a.rs", || {
            std::fs::remove_dir_all(&dir).expect("remove dir");
            symlink(&outside, &dir).expect("swap link");
        });
        assert_eq!(outcome, Err(Unchecked::Outside));

        std::fs::write(sub.join("leaf.rs"), "x\n").expect("write");
        let leaf_outcome = read_text_with(&sub, &top, "sub/leaf.rs", || {
            std::fs::remove_file(sub.join("leaf.rs")).expect("remove");
            symlink(outside.join("a.rs"), sub.join("leaf.rs")).expect("swap leaf");
        });
        assert_eq!(leaf_outcome, Err(Unchecked::Outside));
    }

    #[test]
    fn a_parent_folder_of_a_repository_names_and_checks_card_comments() {
        let tmp = tempfile::tempdir().expect("tmp");
        let parent = tmp.path().join("workspace");
        let repo_a = parent.join("repo-a");
        let repo_b = parent.join("repo-b");
        let elsewhere = tmp.path().join("other-repo");
        std::fs::create_dir_all(repo_a.join("src")).expect("dirs");
        std::fs::create_dir_all(repo_b.join("src")).expect("dirs");
        std::fs::create_dir_all(elsewhere.join("src")).expect("dirs");
        crate::test_support::init_repo_at(&repo_a, &[("src/a.rs", b"one\n"), ("src/c.rs", b"c\n")]);
        crate::test_support::init_repo_at(&repo_b, &[("src/b.rs", b"b\n")]);
        std::fs::write(repo_a.join("src/a.rs"), "one\ntwo\n").expect("write");
        std::fs::write(repo_a.join("src/c.rs"), "c\nd\n").expect("write");
        std::fs::write(repo_b.join("src/b.rs"), "b\nbb\n").expect("write");
        let parent_canon = parent.canonicalize().expect("canon");
        let repo_a_canon = repo_a.canonicalize().expect("canon");
        let repo_b_canon = repo_b.canonicalize().expect("canon");
        let elsewhere_canon = elsewhere.canonicalize().expect("canon");

        assert_eq!(toplevel(&parent), None);
        let rel_a = repo_path(&parent_canon, &repo_a_canon, "src/a.rs").expect("inside parent");
        let rel_b = repo_path(&parent_canon, &repo_b_canon, "src/b.rs").expect("inside parent");
        assert_eq!(rel_a, "repo-a/src/a.rs");
        assert_eq!(rel_b, "repo-b/src/b.rs");
        assert_eq!(repo_path(&parent_canon, &elsewhere_canon, "src/a.rs"), None);

        let mut card_a = ask(&rel_a, 1, &[" one", "+two"]);
        card_a.from_card = true;
        let mut card_b = ask(&rel_b, 1, &[" b", "+bb"]);
        card_b.from_card = true;
        let panel_a = ask("src/c.rs", 1, &[" c", "+d"]);
        assert_eq!(
            check_in(
                &parent,
                Some(&repo_a_canon),
                Some(&parent_canon),
                &[card_a, card_b, panel_a]
            ),
            vec![Checked::Exact, Checked::Exact, Checked::Exact]
        );
    }
}
