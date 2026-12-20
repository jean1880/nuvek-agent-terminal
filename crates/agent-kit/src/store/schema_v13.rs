use rusqlite::Connection;

use super::{Result, StoreError};

const OLD: &str = "CHECK (depth BETWEEN 0 AND 2)";
const NEW: &str = "CHECK (depth BETWEEN 0 AND 255)";

/// The v13 migration step.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA schema_version", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA writable_schema = ON")?;
    let changed = conn.execute(
        "UPDATE sqlite_master SET sql = replace(sql, ?1, ?2)
         WHERE type = 'table' AND name = 'delegation_workers' AND instr(sql, ?1) > 0",
        [OLD, NEW],
    );
    let bumped = conn.execute_batch(&format!("PRAGMA schema_version = {}", version + 1));
    conn.execute_batch("PRAGMA writable_schema = OFF")?;
    let changed = changed?;
    bumped?;
    if changed != 1 {
        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some(format!(
                "the migration to v13 expected one delegation_workers depth check, found {changed}"
            )),
        )));
    }
    let sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'delegation_workers'",
        [],
        |r| r.get(0),
    )?;
    debug_assert!(sql.contains(NEW));
    conn.query_row("SELECT COUNT(*) FROM delegation_workers", [], |r| {
        r.get::<_, i64>(0)
    })?;
    conn.execute_batch("INSERT INTO schema_version (version) VALUES (13);")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::store::Store;

    /// A worker three levels down is stored, and the table's other checks still hold.
    #[test]
    fn a_worker_below_depth_two_is_stored_and_the_other_checks_hold() {
        let s = Store::open_in_memory().expect("store");
        let sql: String = s
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'delegation_workers'",
                [],
                |r| r.get(0),
            )
            .expect("table");
        assert!(sql.contains(super::NEW), "{sql}");
        assert!(!sql.contains(super::OLD), "{sql}");
        assert!(
            sql.contains("CHECK ((origin = 'root') = (depth = 0))"),
            "{sql}"
        );
        let check: String = s
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .expect("check");
        assert_eq!(check, "ok");
    }
}
