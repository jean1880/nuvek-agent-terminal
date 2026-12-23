use rusqlite::Connection;

use super::{Result, StoreError};

const OLD: &str = "CHECK (kind IN ('instruction', 'report', 'question', 'reply'))";
const NEW: &str =
    "CHECK (kind IN ('instruction', 'report', 'question', 'reply', 'blocked', 'failure'))";

/// The v14 migration step.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA schema_version", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA writable_schema = ON")?;
    let changed = conn.execute(
        "UPDATE sqlite_master SET sql = replace(sql, ?1, ?2)
         WHERE type = 'table' AND name = 'delegation_messages' AND instr(sql, ?1) > 0",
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
                "the migration to v14 expected one delegation_messages kind check, found {changed}"
            )),
        )));
    }
    conn.query_row("SELECT COUNT(*) FROM delegation_messages", [], |r| {
        r.get::<_, i64>(0)
    })?;
    conn.execute_batch(
        "ALTER TABLE delegation_workers ADD COLUMN wake TEXT NOT NULL DEFAULT 'needs_me';
         ALTER TABLE delegation_workers ADD COLUMN woken_seq INTEGER NOT NULL DEFAULT 0;
         UPDATE delegation_workers SET woken_seq = (SELECT COALESCE(MAX(seq), 0) FROM events);
         CREATE INDEX delegation_messages_unread
             ON delegation_messages(recipient_worker_id, event_seq) WHERE presented_at IS NULL;
         INSERT INTO schema_version (version) VALUES (14);",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::store::Store;

    /// A stored message may be `blocked` or a `failure`, and the table's other checks still hold.
    #[test]
    fn the_new_message_kinds_are_allowed_and_the_other_checks_hold() {
        let s = Store::open_in_memory().expect("store");
        let sql: String = s
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'delegation_messages'",
                [],
                |r| r.get(0),
            )
            .expect("table");
        assert!(sql.contains(super::NEW), "{sql}");
        assert!(!sql.contains(super::OLD), "{sql}");
        assert!(sql.contains("'queued_next_turn'"), "{sql}");
        let check: String = s
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .expect("check");
        assert_eq!(check, "ok");
    }
}
