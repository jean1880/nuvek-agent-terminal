//! Claude's managed (administrator) settings, read for a plan worker's read-only sandbox.
//!
//! `--restricted` keeps the user's and project's settings out of a delegated Claude, but managed
//! settings still apply, over the app's own `--settings`: one that turned the filesystem rules
//! off, added a writable folder, excluded commands or let them leave the sandbox would leave a
//! plan worker's commands allowed with no card while their writes succeed. So before a Claude
//! plan worker is given its sandboxed commands (at spawn, and again before every process), the
//! managed settings file and its drop-in folder are read, bounded and off the main thread, and
//! judged by [`claude_managed_loosens_read_only`]. One that could loosen the sandbox, or that
//! exists but cannot be read whole or parsed, rules the worker out: its commands are refused.
//! The last verdict is kept for the launch's final snapshot (`attest`), taken on the main thread.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agent_core::delegation::sandbox::claude_managed_loosens_read_only;
use agent_kit::fsutil::{read_bounded, ReadError};

/// The most a managed settings document may hold.
const MAX_DOCUMENT: u64 = 1024 * 1024;
/// The most documents the drop-in folder may hold.
const MAX_DROP_INS: usize = 256;

/// The last verdict read: why the managed settings rule a Claude plan worker's sandboxed
/// commands out, or `None` (nothing read yet counts as nothing found: every launch reads first).
static LAST_BLOCK: Mutex<Option<String>> = Mutex::new(None);

/// The `(root, reason)` pairs already told to a root's thread, so each is said once.
static NOTICED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    /// Where a test's managed settings live: never the machine's own.
    pub(super) static TEST_PATHS: std::cell::RefCell<(PathBuf, PathBuf)> = std::cell::RefCell::new((
        PathBuf::from("/nonexistent/agent-terminal-test/managed-settings.json"),
        PathBuf::from("/nonexistent/agent-terminal-test/managed-settings.d"),
    ));
}

fn paths() -> (PathBuf, PathBuf) {
    #[cfg(test)]
    {
        TEST_PATHS.with(|p| p.borrow().clone())
    }
    #[cfg(not(test))]
    {
        (
            PathBuf::from(agent_core::delegation::sandbox::CLAUDE_MANAGED_SETTINGS),
            PathBuf::from(agent_core::delegation::sandbox::CLAUDE_MANAGED_SETTINGS_DIR),
        )
    }
}

/// Why the managed settings at `file` and in `dir` could loosen a plan worker's read-only
/// sandbox, or `None`. Blocking: run off the main thread. A file or folder that is absent is
/// fine; one that exists but cannot be read whole (not a regular file, too large, not UTF-8,
/// unreadable), is not valid JSON, or a folder with too many documents, rules it out. Only the
/// folder's `*.json` documents are read, in name order.
pub(super) fn claude_managed_block_at(file: &Path, dir: &Path) -> Option<String> {
    let label = |path: &Path| {
        path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    };
    let judge = |path: &Path| -> Option<String> {
        let name = label(path);
        match read_bounded(path, MAX_DOCUMENT) {
            Err(ReadError::NotFound) => None,
            Err(_) => Some(format!("{name}: cannot be read")),
            Ok((_, text)) => match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(doc) => claude_managed_loosens_read_only(&name, &doc),
                Err(_) => Some(format!("{name}: not valid JSON")),
            },
        }
    };
    if let Some(why) = judge(file) {
        return Some(why);
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(format!("{}: cannot be read", label(dir))),
    };
    let mut documents = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Some(format!("{}: cannot be read", label(dir)));
        };
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            documents.push(path);
            if documents.len() > MAX_DROP_INS {
                return Some(format!("{}: too many documents", label(dir)));
            }
        }
    }
    documents.sort();
    documents
        .iter()
        .find_map(|path| judge(path))
        .map(|why| format!("{}/{why}", label(dir)))
}

/// Reads the machine's managed settings off the main thread, keeps the verdict for
/// [`claude_managed_blocked`] and returns it. A reader that could not run counts as unreadable.
pub(super) async fn refresh_claude_managed() -> Option<String> {
    let (file, dir) = paths();
    let verdict = gtk4::gio::spawn_blocking(move || claude_managed_block_at(&file, &dir))
        .await
        .unwrap_or_else(|_| Some("managed settings: could not be checked".to_owned()));
    if let Some(why) = &verdict {
        tracing::warn!(
            reason = why.as_str(),
            "Claude's managed settings rule out plan workers' sandboxed commands"
        );
    }
    *LAST_BLOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = verdict.clone();
    verdict
}

/// The last verdict [`refresh_claude_managed`] read.
pub(super) fn claude_managed_blocked() -> Option<String> {
    LAST_BLOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The notice a root's thread is given, once per reason: redacted, and naming file and key
/// names only.
pub(super) fn notice(root: &str, why: &str) -> Option<String> {
    let mut noticed = NOTICED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (root.to_owned(), why.to_owned());
    if noticed.contains(&key) {
        return None;
    }
    noticed.push(key);
    Some(agent_core::redact::redact(&format!(
        "Claude plan sub-agents' commands are refused: this computer's managed Claude settings \
         could loosen their read-only sandbox ({why})."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("managed-settings.json");
        let dir = tmp.path().join("managed-settings.d");
        (tmp, file, dir)
    }

    #[test]
    fn absent_or_harmless_managed_settings_keep_a_plan_worker_eligible() {
        let (_tmp, file, dir) = setup();
        assert_eq!(claude_managed_block_at(&file, &dir), None);
        std::fs::write(&file, r#"{"model":"m","sandbox":{"enabled":true}}"#).expect("write");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::write(
            dir.join("10-org.json"),
            r#"{"permissions":{"deny":["WebFetch"]}}"#,
        )
        .expect("write");
        // Not a document: ignored.
        std::fs::write(dir.join("README"), "not json").expect("write");
        assert_eq!(claude_managed_block_at(&file, &dir), None);
    }

    #[test]
    fn loosening_unreadable_or_unparseable_managed_settings_rule_a_plan_worker_out() {
        let (_tmp, file, dir) = setup();
        // The file loosens the sandbox.
        std::fs::write(&file, r#"{"sandbox":{"filesystem":{"disabled":true}}}"#).expect("write");
        let why = claude_managed_block_at(&file, &dir).expect("blocked");
        assert!(
            why.contains("managed-settings.json") && why.contains("disabled"),
            "{why}"
        );
        // Not JSON.
        std::fs::write(&file, "{ nope").expect("write");
        assert!(claude_managed_block_at(&file, &dir).is_some_and(|w| w.contains("not valid JSON")));
        // Not a regular file.
        std::fs::remove_file(&file).expect("rm");
        std::fs::create_dir(&file).expect("mkdir");
        assert!(claude_managed_block_at(&file, &dir).is_some_and(|w| w.contains("cannot be read")));
        std::fs::remove_dir(&file).expect("rmdir");
        // Too large.
        std::fs::write(&file, vec![b' '; MAX_DOCUMENT as usize + 1]).expect("write");
        assert!(claude_managed_block_at(&file, &dir).is_some());
        std::fs::remove_file(&file).expect("rm");
        // A drop-in loosens it, in the order Claude reads them.
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::write(dir.join("10-ok.json"), "{}").expect("write");
        std::fs::write(
            dir.join("20-loose.json"),
            r#"{"sandbox":{"excludedCommands":["make *"]}}"#,
        )
        .expect("write");
        let why = claude_managed_block_at(&file, &dir).expect("blocked");
        assert!(why.starts_with("managed-settings.d/20-loose.json"), "{why}");
        std::fs::write(dir.join("20-loose.json"), "[").expect("write");
        assert!(claude_managed_block_at(&file, &dir).is_some());
        std::fs::remove_file(dir.join("20-loose.json")).expect("rm");
        assert_eq!(claude_managed_block_at(&file, &dir), None);
        // Unreadable (skipped when the tests run as root, who reads it anyway).
        let secret = dir.join("30-secret.json");
        std::fs::write(
            &secret,
            r#"{"sandbox":{"filesystem":{"allowWrite":["/"]}}}"#,
        )
        .expect("write");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::read(&secret).is_err() {
            assert!(claude_managed_block_at(&file, &dir)
                .is_some_and(|w| w.contains("30-secret.json: cannot be read")));
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            assert!(claude_managed_block_at(&file, &dir)
                .is_some_and(|w| w.contains("managed-settings.d: cannot be read")));
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(claude_managed_block_at(&file, &dir).is_some());
    }

    #[test]
    fn the_notice_is_said_once_per_root_and_reason_and_names_no_value() {
        let why = "managed-settings.json: it sets sandbox.filesystem.disabled";
        let first = notice("w_noticeroot1", why).expect("first");
        assert!(first.contains(why) && first.contains("refused"), "{first}");
        assert_eq!(notice("w_noticeroot1", why), None);
        assert!(notice("w_noticeroot2", why).is_some());
    }
}
