//! The daily `PRAGMA quick_check` of the file store. It reports only: a damaged store is never
//! moved, repaired or deleted.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::{preflight, Result, BUSY_TIMEOUT};

/// [`Store::meta`] key of when the check last ran (Unix seconds).
pub const LAST_QUICK_CHECK_KEY: &str = "last_quick_check";

const CHECK_EVERY_SECS: u64 = 24 * 60 * 60;
/// Findings kept of a failed check: one damaged page can give a hundred.
const FINDINGS_SHOWN: usize = 3;

/// What [`daily_quick_check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickCheck {
    /// It ran less than a day ago.
    NotDue,
    Sound,
    Damaged {
        /// SQLite's first findings.
        found: String,
        /// The newest pre-upgrade backup that passes the same check.
        backup: Option<PathBuf>,
    },
}

/// Never run, unreadable, a day old, or dated ahead of the clock.
fn is_due(last: Option<&str>, now: u64) -> bool {
    last.and_then(|v| v.parse::<u64>().ok())
        .is_none_or(|last| last > now || now - last >= CHECK_EVERY_SECS)
}

/// `PRAGMA quick_check`: `["ok"]` for a sound database, else its findings.
fn quick_check(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("PRAGMA quick_check")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Checks the store at `path` when a day has passed since the time under
/// [`LAST_QUICK_CHECK_KEY`], which the caller records. Reads the whole database: run it off
/// the main thread. Its connection is read-only: no upgrade, lock or permission change.
/// `Err` when the check could not be made (the store is busy, say).
pub fn daily_quick_check(path: &Path, now: u64) -> Result<QuickCheck> {
    let findings = (|| -> Result<Option<Vec<String>>> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let last: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [LAST_QUICK_CHECK_KEY],
                |r| r.get(0),
            )
            .optional()?;
        if !is_due(last.as_deref(), now) {
            return Ok(None);
        }
        Ok(Some(quick_check(&conn)?))
    })();
    let found = match findings {
        Ok(None) => return Ok(QuickCheck::NotDue),
        Ok(Some(rows)) if rows == ["ok"] => return Ok(QuickCheck::Sound),
        Ok(Some(rows)) => rows
            .into_iter()
            .take(FINDINGS_SHOWN)
            .collect::<Vec<_>>()
            .join("; "),
        // Damage SQLite cannot even walk is an error, not a row.
        Err(e) if e.is_corrupt() => e.to_string(),
        Err(e) => return Err(e),
    };
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    Ok(QuickCheck::Damaged {
        found,
        backup: preflight::newest_intact_backup(&real),
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom, Write};

    use super::*;
    use crate::store::Store;

    const NOW: u64 = 2_000_000_000;

    #[test]
    fn a_check_is_due_once_a_day() {
        assert!(is_due(None, NOW));
        assert!(is_due(Some("junk"), NOW));
        assert!(!is_due(Some(&(NOW - 3600).to_string()), NOW));
        assert!(is_due(Some(&(NOW - CHECK_EVERY_SECS).to_string()), NOW));
        assert!(is_due(Some(&(NOW + 1).to_string()), NOW));
    }

    #[test]
    fn the_check_changes_nothing_about_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("threads.db");
        drop(Store::open(&path).expect("new store"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        assert_eq!(
            daily_quick_check(&path, NOW).expect("checked"),
            QuickCheck::Sound
        );
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    #[test]
    fn a_damaged_store_is_reported_with_its_backup_and_left_in_place() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("threads.db");
        drop(Store::open(&path).expect("new store"));
        assert_eq!(
            daily_quick_check(&path, NOW).expect("checked"),
            QuickCheck::Sound
        );

        let backups = dir.path().join(preflight::BACKUP_DIR);
        std::fs::create_dir(&backups).expect("backups");
        let backup = backups.join("threads-v3-100-7-100.db");
        std::fs::copy(&path, &backup).expect("copy");

        // A table of its own, so the store still opens; then its page is overwritten.
        let conn = rusqlite::Connection::open(&path).expect("open");
        conn.execute_batch("CREATE TABLE scratch (x); INSERT INTO scratch VALUES (zeroblob(100));")
            .expect("table");
        let number = |sql: &str| -> u64 {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0))
                .expect("number") as u64
        };
        let page = number("PRAGMA page_size");
        let root = number("SELECT rootpage FROM sqlite_master WHERE name = 'scratch'");
        drop(conn);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("file");
        file.seek(SeekFrom::Start((root - 1) * page)).expect("seek");
        file.write_all(&vec![0xa5; page as usize]).expect("damage");
        drop(file);
        let damaged = std::fs::read(&path).expect("read");

        let QuickCheck::Damaged {
            found,
            backup: named,
        } = daily_quick_check(&path, NOW).expect("checked")
        else {
            panic!("the damage was not seen");
        };
        assert!(!found.is_empty());
        assert_eq!(
            named,
            Some(std::fs::canonicalize(&backup).expect("real path"))
        );
        assert!(backup.exists());
        assert_eq!(std::fs::read(&path).expect("read"), damaged);
    }

    #[test]
    fn a_store_checked_today_is_not_checked_again() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("threads.db");
        let store = Store::open(&path).expect("new store");
        store
            .set_meta(LAST_QUICK_CHECK_KEY, &(NOW - 60).to_string())
            .expect("recorded");
        assert_eq!(
            daily_quick_check(&path, NOW).expect("read"),
            QuickCheck::NotDue
        );
    }
}
