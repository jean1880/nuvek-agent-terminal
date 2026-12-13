//! Schema v12: indexes only. The delegation event page's walk is covered, two worker indexes no
//! query needs are dropped, and the pinned threads are indexed. An older build refuses the
//! upgraded store (`SchemaTooNew`).

/// The v12 migration step. `delegation_event_links_worker` keeps its name: the page query names
/// it. The workers' `driver` refers to `drivers`, whose rows are never deleted, and the one
/// search by their `state` is the recovery at start-up, over a small table.
pub(crate) const SCHEMA_V12: &str = "
DROP INDEX delegation_event_links_worker;
CREATE INDEX delegation_event_links_worker
    ON delegation_event_links(worker_id, event_seq, root_id);
DROP INDEX delegation_workers_driver;
DROP INDEX delegation_workers_state;
CREATE INDEX threads_pinned ON threads(pin_rank) WHERE pin_rank IS NOT NULL;
INSERT INTO schema_version (version) VALUES (12);
";

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use crate::store::delegation_typed::PAGE_SCOPE_SQL;
    use crate::store::{migrate_locked_to, schema_version_within, StoreError, RENUMBER_PINS_SQL};

    fn plan(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("prepare");
        let values = vec![1; stmt.parameter_count()];
        stmt.query_map(rusqlite::params_from_iter(values), |r| r.get(3))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("plan")
    }

    #[test]
    fn a_v11_store_migrates_to_v12_changing_only_indexes() {
        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL)")
            .expect("version table");
        // As the real migration runs its steps: table rebuilds need foreign keys off.
        conn.execute_batch("PRAGMA foreign_keys = OFF")
            .expect("foreign keys off");
        migrate_locked_to(&conn, 0, 11).expect("a v11 store");
        conn.execute_batch(
            "INSERT INTO threads (id, title, cwd, created_at, updated_at, pin_rank)
                 VALUES ('t1', 'first', '/w', 1, 2, 4), ('t2', 'second', '/w', 3, 4, NULL);",
        )
        .expect("rows");
        let objects = || -> Vec<(String, String)> {
            conn.prepare("SELECT name, COALESCE(sql, '') FROM sqlite_master ORDER BY name")
                .expect("prepare")
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("objects")
        };
        let before = objects();

        migrate_locked_to(&conn, 11, 12).expect("migrate");

        let after = objects();
        let gone: Vec<&str> = before
            .iter()
            .filter(|o| !after.contains(o))
            .map(|o| o.0.as_str())
            .collect();
        let new: Vec<&str> = after
            .iter()
            .filter(|o| !before.contains(o))
            .map(|o| o.0.as_str())
            .collect();
        assert_eq!(
            gone,
            [
                "delegation_event_links_worker",
                "delegation_workers_driver",
                "delegation_workers_state"
            ]
        );
        assert_eq!(new, ["delegation_event_links_worker", "threads_pinned"]);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
            .expect("count");
        assert_eq!(rows, 2);
        assert!(matches!(
            schema_version_within(&conn, 11),
            Err(StoreError::SchemaTooNew {
                found: 12,
                supported: 11
            })
        ));

        let page = plan(&conn, PAGE_SCOPE_SQL);
        assert!(
            page.iter()
                .any(|step| step.contains("USING COVERING INDEX delegation_event_links_worker")),
            "{page:#?}"
        );
        let pins = plan(&conn, RENUMBER_PINS_SQL);
        for table in ["threads", "o"] {
            assert!(
                pins.iter().any(
                    |step| step.split(' ').nth(1).is_some_and(|name| name == table)
                        && step.contains("threads_pinned")
                ),
                "{table}: {pins:#?}"
            );
        }
    }
}
