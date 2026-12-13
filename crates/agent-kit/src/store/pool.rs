//! Read connections kept open for the app's worker threads ([`Store::with_pooled`]), so a read
//! does not pay for an open each time and its prepared statements are used again.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{preflight, Result, Store, SCHEMA_VERSION};

/// Most connections kept while nothing reads.
const MAX_IDLE: usize = 4;

/// A connection waiting for its next read, and the file it has open.
struct Idle {
    path: PathBuf,
    file: (u64, u64),
    store: Store,
}

static IDLE: Mutex<Vec<Idle>> = Mutex::new(Vec::new());

/// The resolved path and the (device, inode) of the file there now.
fn identify(path: &Path) -> Option<(PathBuf, (u64, u64))> {
    let path = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    Some((path, (meta.dev(), meta.ino())))
}

/// An idle connection to the file at `path`, still at this build's schema. Connections to a file
/// no longer there are closed.
fn take(path: &Path, file: (u64, u64)) -> Option<Store> {
    loop {
        let idle = {
            let mut all = IDLE.lock().ok()?;
            all.retain(|i| i.path != path || i.file == file);
            let at = all.iter().position(|i| i.path == path)?;
            all.swap_remove(at)
        };
        // A newer build may have upgraded the store since: then this one is closed, and the
        // open that follows refuses it.
        if preflight::read_version(&idle.store.conn).is_ok_and(|v| v == SCHEMA_VERSION) {
            return Some(idle.store);
        }
    }
}

impl Store {
    /// Runs `job`, a read, on a connection to the store at `path` kept from an earlier read, or
    /// on a new one ([`Store::open`]). The connection is kept for the next read unless the job
    /// panicked or left a transaction open. A store a newer build wrote is refused
    /// ([`super::StoreError::SchemaTooNew`]).
    pub fn with_pooled<T>(path: &Path, job: impl FnOnce(&Store) -> T) -> Result<T> {
        let mut found = identify(path);
        let kept = found.as_ref().and_then(|(p, file)| take(p, *file));
        let store = match kept {
            Some(store) => store,
            None => {
                let store = Store::open(path)?;
                // The open may have made the file.
                found = found.or_else(|| identify(path));
                store
            }
        };
        let out = job(&store);
        if let (Some((path, file)), true) = (found, store.conn.is_autocommit()) {
            // As a close would: nothing a stream held waits for the next read.
            store.end_streams();
            if let Ok(mut all) = IDLE.lock() {
                if all.len() < MAX_IDLE {
                    all.push(Idle { path, file, store });
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StoreError;

    fn fresh() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tmp");
        let path = std::fs::canonicalize(dir.path())
            .expect("real")
            .join("threads.db");
        drop(Store::open(&path).expect("create"));
        (dir, path)
    }

    fn preflights(path: &Path) -> usize {
        let runs = preflight::RUNS.lock().expect("runs");
        runs.iter().filter(|p| *p == path).count()
    }

    #[test]
    fn several_reads_share_one_preflight_and_one_connection() {
        let (_dir, path) = fresh();
        Store::with_pooled(&path, |s| {
            s.conn
                .execute_batch("CREATE TEMP TABLE same_connection (x)")
                .expect("temp");
        })
        .expect("first read");
        for _ in 0..3 {
            let kept = Store::with_pooled(&path, |s| {
                s.conn.prepare("SELECT x FROM same_connection").is_ok()
            })
            .expect("read");
            assert!(kept, "the connection was reused");
        }
        drop(Store::open(&path).expect("an open of its own"));
        assert_eq!(preflights(&path), 1);
    }

    #[test]
    fn a_store_made_newer_after_the_first_read_is_refused() {
        let (_dir, path) = fresh();
        drop(Store::open(&path).expect("preflighted"));
        Store::with_pooled(&path, |_| ()).expect("read");
        rusqlite::Connection::open(&path)
            .expect("raw")
            .execute("INSERT INTO schema_version (version) VALUES (99)", [])
            .expect("newer");
        for refused in [
            Store::with_pooled(&path, |_| ()).err(),
            Store::open(&path).err(),
        ] {
            assert!(
                matches!(refused, Some(StoreError::SchemaTooNew { found: 99, .. })),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_replaced_file_is_read_on_a_new_connection() {
        let (_dir, path) = fresh();
        Store::with_pooled(&path, |s| {
            s.create_thread("/old", None).expect("thread");
        })
        .expect("first");
        std::fs::remove_file(&path).expect("remove");
        for side in ["-wal", "-shm"] {
            let mut name = path.clone().into_os_string();
            name.push(side);
            let _ = std::fs::remove_file(name);
        }
        drop(Store::open(&path).expect("a new store"));
        let threads = Store::with_pooled(&path, |s| s.list_threads(true).expect("list").len());
        assert_eq!(threads.expect("read"), 0);
    }

    #[test]
    fn an_open_after_the_preflight_waits_for_an_upgrader() {
        let (_dir, path) = fresh();
        drop(Store::open(&path).expect("preflighted"));
        assert_eq!(preflights(&path), 1);
        let mut name = path.clone().into_os_string();
        name.push(".upgrade-lock");
        let lock = std::fs::File::create(name).expect("lock file");
        lock.lock().expect("held by an upgrader");
        let wait = std::time::Duration::from_millis(100);
        let hooks = preflight::Hooks {
            lock_wait: Some(wait),
            ..preflight::Hooks::default()
        };
        let started = std::time::Instant::now();
        let error = Store::open_with(&path, &hooks).err().expect("busy");
        assert!(error.is_busy(), "{error}");
        assert!(started.elapsed() >= wait, "it waited");
        // Other readers do not exclude one another.
        lock.unlock().expect("upgrader done");
        lock.lock_shared().expect("another reader");
        drop(Store::open_with(&path, &hooks).expect("opens beside a reader"));
        assert_eq!(preflights(&path), 1);
    }

    #[test]
    fn an_upgrade_lock_held_past_the_deadline_reports_busy() {
        let (_dir, path) = fresh();
        let mut name = path.clone().into_os_string();
        name.push(".upgrade-lock");
        let lock = std::fs::File::create(name).expect("lock file");
        lock.lock().expect("held elsewhere");
        let hooks = preflight::Hooks {
            lock_wait: Some(std::time::Duration::from_millis(50)),
            ..preflight::Hooks::default()
        };
        let error = Store::open_with(&path, &hooks).err().expect("busy");
        assert!(error.is_busy(), "{error}");
    }
}
