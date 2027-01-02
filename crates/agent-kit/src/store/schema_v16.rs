pub(crate) const SCHEMA_V16: &str = "
ALTER TABLE merge_queues ADD COLUMN resolver TEXT;
ALTER TABLE merge_queue_entries ADD COLUMN resolve_tries INTEGER NOT NULL DEFAULT 0
    CHECK (resolve_tries >= 0);
ALTER TABLE merge_queue_entries ADD COLUMN resolving INTEGER NOT NULL DEFAULT 0
    CHECK (resolving IN (0, 1));
ALTER TABLE merge_queue_entries ADD COLUMN resolve_commit TEXT;
ALTER TABLE merge_queue_entries ADD COLUMN resolve_note TEXT NOT NULL DEFAULT '';
ALTER TABLE merge_queue_entries ADD COLUMN resolve_diff TEXT NOT NULL DEFAULT '';
INSERT INTO schema_version (version) VALUES (16);
";

#[cfg(test)]
mod tests {
    use crate::store::{migrate_locked_to, MergeState, Store};
    use rusqlite::Connection;

    #[test]
    fn a_v15_queue_and_its_branches_are_kept_with_no_agent_chosen() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("threads.db");
        {
            let conn = Connection::open(&path).expect("open");
            conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL)")
                .expect("version table");
            conn.execute_batch("PRAGMA foreign_keys = OFF")
                .expect("foreign keys off");
            migrate_locked_to(&conn, 0, 15).expect("a v15 store");
            conn.execute_batch(
                "INSERT INTO merge_queues (id, repo, collecting, test_command, timeout_secs,
                     readable, created_at, updated_at)
                     VALUES ('q', '/r', 'sprint', 'true', 60, '[]', 1, 1);
                 INSERT INTO merge_queue_entries (queue_id, branch, branch_tip, state, queued_at)
                     VALUES ('q', 'feat', 'aaa', 'conflict', 1);",
            )
            .expect("rows");
        }
        let store = Store::open(&path).expect("upgrade");
        let queue = store.merge_queue("q").expect("read").expect("kept");
        assert_eq!(queue.settings.resolver, None);
        let entry = &store.merge_entries("q").expect("entries")[0];
        assert_eq!(entry.state, MergeState::Conflict);
        assert_eq!(entry.resolution, Default::default());
    }
}
