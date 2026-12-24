use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::{preflight, Result, BUSY_TIMEOUT};

pub const LAST_QUICK_CHECK_KEY: &str = "last_quick_check";

const CHECK_EVERY_SECS: u64 = 24 * 60 * 60;
const FINDINGS_SHOWN: usize = 3;

/// What [`daily_quick_check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickCheck {
    NotDue,
    Sound,
    Damaged {
        found: String,
        backup: Option<PathBuf>,
    },
}

/// Returns whether a quick check is due.
fn is_due(last: Option<&str>, now: u64) -> bool {
    last.and_then(|v| v.parse::<u64>().ok())
        .is_none_or(|last| last > now || now - last >= CHECK_EVERY_SECS)
}

/// Runs `PRAGMA quick_check` and returns its findings.
fn quick_check(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("PRAGMA quick_check")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Runs a quick check of the store when one is due, removing old backups only if it is sound.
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
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let found = match findings {
        Ok(None) => return Ok(QuickCheck::NotDue),
        Ok(Some(rows)) if rows == ["ok"] => {
            preflight::prune_backups(&real);
            return Ok(QuickCheck::Sound);
        }
        Ok(Some(rows)) => rows
            .into_iter()
            .take(FINDINGS_SHOWN)
            .collect::<Vec<_>>()
            .join("; "),
        Err(e) if e.is_corrupt() => e.to_string(),
        Err(e) => return Err(e),
    };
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
        let store = std::fs::read(&path).expect("read");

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
        let clones = ["threads-v4-200-7-200.db", "threads-v5-300-7-300.db"].map(|name| {
            let clone = backups.join(name);
            std::fs::copy(&path, &clone).expect("copy");
            clone
        });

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
        assert!(
            backup.exists(),
            "the last good backup outlives two damaged ones"
        );
        assert_eq!(std::fs::read(&path).expect("read"), damaged);

        std::fs::write(&path, store).expect("repair");
        assert_eq!(
            daily_quick_check(&path, NOW).expect("checked"),
            QuickCheck::Sound
        );
        assert!(!backup.exists(), "a sound store keeps the newest two");
        assert!(clones.iter().all(|clone| clone.exists()));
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
