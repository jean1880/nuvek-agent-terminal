pub(crate) const SCHEMA_V15: &str = "
CREATE TABLE merge_queues (
    id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    collecting TEXT NOT NULL,
    test_command TEXT NOT NULL,
    timeout_secs INTEGER NOT NULL CHECK (timeout_secs > 0),
    readable TEXT NOT NULL,
    stopped INTEGER NOT NULL DEFAULT 0 CHECK (stopped IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (repo, collecting)
);
CREATE TABLE merge_queue_entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    queue_id TEXT NOT NULL REFERENCES merge_queues(id) ON DELETE CASCADE,
    branch TEXT NOT NULL,
    branch_tip TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('queued', 'testing', 'passed', 'merged',
        'already_merged', 'conflict', 'tests_failed', 'timed_out', 'unmergeable')),
    before_commit TEXT,
    merge_commit TEXT,
    after_commit TEXT,
    test_command TEXT,
    exit_code INTEGER,
    output_tail TEXT NOT NULL DEFAULT '',
    queued_at INTEGER NOT NULL,
    tests_started_at INTEGER,
    tests_ended_at INTEGER,
    finished_at INTEGER
);
CREATE INDEX merge_queue_entries_queue ON merge_queue_entries(queue_id, id);
CREATE UNIQUE INDEX merge_queue_entries_waiting
    ON merge_queue_entries(queue_id, branch, branch_tip)
    WHERE state IN ('queued', 'testing', 'passed');
INSERT INTO schema_version (version) VALUES (15);
";

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use crate::store::migrate_locked_to;

    #[test]
    fn a_v14_store_migrates_to_v15_adding_only_the_queue_tables() {
        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL)")
            .expect("version table");
        conn.execute_batch("PRAGMA foreign_keys = OFF")
            .expect("foreign keys off");
        migrate_locked_to(&conn, 0, 14).expect("a v14 store");
        let objects = || -> Vec<(String, String)> {
            conn.prepare(
                "SELECT name, COALESCE(sql, '') FROM sqlite_master
                 WHERE name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .expect("prepare")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("objects")
        };
        let before = objects();

        migrate_locked_to(&conn, 14, 15).expect("migrate");

        let after = objects();
        assert!(before.iter().all(|o| after.contains(o)));
        let new: Vec<&str> = after
            .iter()
            .filter(|o| !before.contains(o))
            .map(|o| o.0.as_str())
            .collect();
        assert_eq!(
            new,
            [
                "merge_queue_entries",
                "merge_queue_entries_queue",
                "merge_queue_entries_waiting",
                "merge_queues"
            ]
        );
    }
}
