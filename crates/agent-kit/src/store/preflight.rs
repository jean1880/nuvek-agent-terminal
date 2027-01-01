use std::fs;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::{migrate_locked, rebuilds_rows, StoreError, BUSY_TIMEOUT, SCHEMA_VERSION};

type Result<T> = std::result::Result<T, StoreError>;

pub const PRE_V4_BACKUP_KEY: &str = "pre_v4_backup";

pub const BACKUP_DIR: &str = "backups";

const BACKUPS_KEPT: usize = 2;
const TMP_PREFIX: &str = ".tmp-";
const COPY_PAGES: i32 = 4096;

/// What an upgrade is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeStep {
    Waiting,
    BackingUp { percent: Option<u8> },
    CheckingBackup,
    Migrating { version: i64 },
    Saving,
}

const MIGRATION_SAYS: [&str; SCHEMA_VERSION as usize] = [
    "creating the store",
    "adding room for app state",
    "rebuilding the agent session list for Codex",
    "adding sub-agents",
    "linking events to sub-agent runs",
    "rebuilding the agent session list for local models",
    "rebuilding sub-agent records for local models",
    "rebuilding thread and sub-agent records",
    "moving sub-agent request state",
    "rebuilding sub-agent requests",
    "adding pins, tags, search, schedules and spending",
    "updating the sub-agent activity index",
    "allowing deeper sub-agents",
    "adding sub-agent wake-ups",
    "adding the merge queue",
    "letting an agent resolve conflicts in the merge queue",
];

impl UpgradeStep {
    /// Returns the line the user is shown for this step.
    pub fn says(self) -> String {
        match self {
            Self::Waiting => "Preparing to update your threads…".to_owned(),
            Self::BackingUp { percent: None } => "Backing up your threads…".to_owned(),
            Self::BackingUp { percent: Some(n) } => format!("Backing up your threads… {n}%"),
            Self::CheckingBackup => "Checking the backup…".to_owned(),
            Self::Migrating { version } => {
                let what = usize::try_from(version - 1)
                    .ok()
                    .and_then(|i| MIGRATION_SAYS.get(i))
                    .copied()
                    .unwrap_or("changing the store");
                format!("Updating your threads: {what}…")
            }
            Self::Saving => "Saving the updated threads…".to_owned(),
        }
    }
}

type ProgressFn = dyn Fn(UpgradeStep) + Send + Sync;

/// Who is told the steps of an upgrade.
#[derive(Clone, Default)]
pub(crate) struct Progress(Option<Arc<ProgressFn>>);

impl Progress {
    fn tell(&self, step: UpgradeStep) {
        if let Some(tell) = &self.0 {
            tell(step);
        }
    }
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Progress").field(&self.0.is_some()).finish()
    }
}

/// Returns whether the store at `path` is at an older schema than this build's.
pub fn needs_upgrade(path: &Path) -> bool {
    path.exists()
        && Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(StoreError::from)
        .and_then(|conn| read_version(&conn))
        .is_ok_and(|version| (1..SCHEMA_VERSION).contains(&version))
}

/// What the preflight did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Fresh,
    Current { backup: Option<String> },
    Migrated { from: i64, backup: Option<PathBuf> },
}

/// Points in the sequence a test can make fail.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    AfterReserve,
    AfterBackup,
    CorruptBackup,
    AfterVerify,
    BeforeCommit,
}

/// Who follows the preflight, and its test hooks.
#[derive(Debug, Clone, Default)]
pub(crate) struct Hooks {
    pub progress: Progress,
    #[cfg(test)]
    pub no_clone: bool,
    #[cfg(test)]
    pub fault: Option<Fault>,
    #[cfg(test)]
    pub hold: std::time::Duration,
    #[cfg(test)]
    pub trace: Option<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
    #[cfg(test)]
    pub lock_wait: Option<std::time::Duration>,
    #[cfg(test)]
    pub before_backup: Option<fn(&Path)>,
    #[cfg(test)]
    pub before_publish: Option<fn(&Path)>,
    #[cfg(test)]
    pub after_initial_version: Option<fn(&Path)>,
    #[cfg(test)]
    pub backup_max_pages: Option<i64>,
}

impl Hooks {
    /// Returns the hooks with `tell` told each step.
    pub(crate) fn telling(mut self, tell: impl Fn(UpgradeStep) + Send + Sync + 'static) -> Self {
        self.progress = Progress(Some(Arc::new(tell)));
        self
    }

    #[cfg(test)]
    fn fail_at(&self, at: Fault) -> Result<()> {
        if self.fault == Some(at) {
            return Err(StoreError::Upgrade(format!("injected failure: {at:?}")));
        }
        Ok(())
    }

    /// Records one step for the ordering tests.
    fn note(&self, _step: &str) {
        #[cfg(test)]
        if let Some(trace) = &self.trace {
            if let Ok(mut t) = trace.lock() {
                t.push(_step.to_owned());
            }
        }
    }
}

/// A file's identity as (device, inode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    fn of(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

/// Returns the identity of what `path` names, refusing a symlink.
fn id_of_path(path: &Path, what: &str) -> Result<FileId> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| StoreError::Upgrade(format!("stat {what} {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Upgrade(format!(
            "{what} {} became a symlink; refusing to upgrade",
            path.display()
        )));
    }
    Ok(FileId::of(&meta))
}

/// Checks that `path` still names the object identified as `expected`.
fn expect_same(path: &Path, expected: FileId, what: &str) -> Result<()> {
    if id_of_path(path, what)? != expected {
        return Err(StoreError::Upgrade(format!(
            "{what} {} was replaced during the upgrade; refusing to continue",
            path.display()
        )));
    }
    Ok(())
}

/// Returns the process's effective uid.
fn effective_uid() -> Option<u32> {
    Some(crate::fsutil::effective_uid())
}

/// Returns the process's effective gid, or `None` on macOS.
fn effective_gid() -> Option<u32> {
    (!cfg!(target_os = "macos")).then(|| unsafe { libc::getegid() })
}

/// Returns whether users other than the owner can write to a folder of `mode` and group `gid`.
fn others_can_write(mode: u32, gid: u32, own_gid: Option<u32>) -> bool {
    mode & 0o002 != 0 || (mode & 0o020 != 0 && own_gid != Some(gid))
}

/// Returns the app's own canonical state directory, if it exists.
fn app_state_dir() -> Option<PathBuf> {
    let xdg = std::env::var("XDG_STATE_HOME").ok();
    let home = std::env::var("HOME").ok();
    let db = super::default_path(xdg.as_deref(), home.as_deref())?;
    fs::canonicalize(db.parent()?).ok()
}

#[cfg(test)]
static TEST_APP_DIRS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Test hook: `dir` counts as the app's own state directory.
#[cfg(test)]
pub(crate) fn treat_as_app_dir(dir: &Path) {
    if let (Ok(real), Ok(mut dirs)) = (fs::canonicalize(dir), TEST_APP_DIRS.lock()) {
        dirs.push(real);
    }
}

/// Returns whether `dir` is exactly the app's own state directory.
pub(crate) fn is_app_dir(dir: &Path) -> bool {
    let Ok(real) = fs::canonicalize(dir) else {
        return false;
    };
    #[cfg(test)]
    if TEST_APP_DIRS.lock().is_ok_and(|dirs| dirs.contains(&real)) {
        return true;
    }
    app_state_dir().is_some_and(|app| app == real)
}

/// Makes the directory that holds the store trustworthy before anything in it is opened.
pub(crate) fn trust_dir(dir: &Path) -> Result<()> {
    let named = id_of_path(dir, "the store directory")?;
    let handle = fs::File::open(dir)
        .map_err(|e| StoreError::Upgrade(format!("open the store directory: {e}")))?;
    let meta = handle
        .metadata()
        .map_err(|e| StoreError::Upgrade(format!("stat the store directory: {e}")))?;
    if FileId::of(&meta) != named {
        return Err(StoreError::Upgrade(format!(
            "the store directory {} was replaced while it was opened",
            dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(StoreError::Upgrade(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    if effective_uid().is_some_and(|uid| uid != meta.uid()) {
        return Err(StoreError::Upgrade(format!(
            "the store directory {} belongs to another user; move the store into a directory of \
             your own",
            dir.display()
        )));
    }
    if others_can_write(meta.mode(), meta.gid(), effective_gid()) && !is_app_dir(dir) {
        return Err(StoreError::Upgrade(format!(
            "the store directory {} is writable by other users; make it private (chmod go-w) or \
             move the store into the app's own state directory",
            dir.display()
        )));
    }
    if meta.mode() & 0o022 != 0 && is_app_dir(dir) {
        handle
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|e| StoreError::Upgrade(format!("make the store directory private: {e}")))?;
    }
    expect_same(dir, named, "the store directory")
}

/// Resolves an existing database path and makes its directory trustworthy.
pub(crate) fn resolve(db: &Path) -> Result<PathBuf> {
    let real = fs::canonicalize(db)
        .map_err(|e| StoreError::Upgrade(format!("resolve {}: {e}", db.display())))?;
    let meta = fs::symlink_metadata(&real)
        .map_err(|e| StoreError::Upgrade(format!("stat {}: {e}", real.display())))?;
    if !meta.is_file() {
        return Err(StoreError::Upgrade(format!(
            "{} is not a regular file",
            real.display()
        )));
    }
    let parent = real
        .parent()
        .ok_or_else(|| StoreError::Upgrade("the store has no directory".into()))?;
    trust_dir(parent)?;
    Ok(real)
}

/// Expands to nothing outside tests.
#[cfg(not(test))]
macro_rules! fail_at {
    ($hooks:expr, $at:ident) => {
        let _ = &$hooks;
    };
}
#[cfg(test)]
macro_rules! fail_at {
    ($hooks:expr, $at:ident) => {
        $hooks.fail_at(Fault::$at)?
    };
}

fn upgrade_err(what: &str) -> impl FnOnce(std::io::Error) -> StoreError + '_ {
    move |e| StoreError::Upgrade(format!("{what}: {e}"))
}

/// Returns the path of the lock file that serialises upgrade openers.
fn lock_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".upgrade-lock");
    PathBuf::from(name)
}

const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Opens and locks `db`'s upgrade lock file.
fn upgrade_lock(db: &Path, shared: bool, hooks: &Hooks) -> Result<fs::File> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path(db))
        .map_err(upgrade_err("open the upgrade lock"))?;
    let wait = LOCK_WAIT;
    #[cfg(test)]
    let wait = hooks.lock_wait.unwrap_or(wait);
    #[cfg(not(test))]
    let _ = hooks;
    let deadline = Instant::now() + wait;
    loop {
        let tried = if shared {
            lock.try_lock_shared()
        } else {
            lock.try_lock()
        };
        match tried {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("another process still holds the upgrade lock".into()),
                )));
            }
            Err(fs::TryLockError::Error(e)) => return Err(upgrade_err("take the upgrade lock")(e)),
        }
    }
}

static PREFLIGHTED: Mutex<Vec<(PathBuf, FileId)>> = Mutex::new(Vec::new());

/// Runs the preflight once per database and process.
pub(crate) fn run_once(db: &Path, hooks: &Hooks) -> Result<()> {
    let key = (db.to_owned(), id_of_path(db, "the database")?);
    let done = PREFLIGHTED.lock().is_ok_and(|done| done.contains(&key));
    if done {
        let _lock = upgrade_lock(db, true, hooks)?;
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        if read_version(&conn)? == SCHEMA_VERSION {
            return Ok(());
        }
    }
    run(db, hooks)?;
    if let Ok(mut all) = PREFLIGHTED.lock() {
        if !all.contains(&key) {
            all.push(key);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) static RUNS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Reads the schema version without writing.
pub(crate) fn read_version(conn: &Connection) -> Result<i64> {
    let has: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version')",
        [],
        |r| r.get(0),
    )?;
    if !has {
        return Ok(0);
    }
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |r| r.get(0),
    )?)
}

fn recorded_backup(conn: &Connection) -> Result<Option<String>> {
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
        [],
        |r| r.get(0),
    )?;
    if !has_meta {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [PRE_V4_BACKUP_KEY],
            |r| r.get(0),
        )
        .optional()?)
}

/// Rows the backup must hold: the tables every schema since v1 has.
fn counts(conn: &Connection) -> Result<(i64, i64, i64)> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM threads), (SELECT COUNT(*) FROM provider_threads),
                (SELECT COUNT(*) FROM events)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// fsyncs a directory, so the entries created in it survive a power loss.
fn sync_dir(dir: &Path, hooks: &Hooks, step: &str) -> Result<()> {
    hooks.note(step);
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| StoreError::Upgrade(format!("sync {}: {e}", dir.display())))
}

/// Returns the backup directory beside the database, making it private.
fn private_backup_dir(db: &Path, hooks: &Hooks) -> Result<(PathBuf, FileId)> {
    let parent = db
        .parent()
        .ok_or_else(|| StoreError::Upgrade("the store has no directory".into()))?;
    let dir = parent.join(BACKUP_DIR);
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(upgrade_err("create the backup directory")(e)),
    }
    let meta = fs::symlink_metadata(&dir).map_err(upgrade_err("stat the backup directory"))?;
    let owner = effective_uid().unwrap_or_else(|| meta.uid());
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != owner {
        return Err(StoreError::Upgrade(format!(
            "{} is not a private directory of yours (a symlink, a file or another user's); move \
             it aside and start the app again",
            dir.display()
        )));
    }
    if meta.mode() & 0o777 != 0o700 {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(upgrade_err("make the backup directory private"))?;
    }
    sync_dir(parent, hooks, "sync parent")?;
    Ok((dir, FileId::of(&meta)))
}

/// Makes `to` share every block of `from`, where the filesystem can.
#[cfg(target_os = "linux")]
fn clone_file(from: &fs::File, to: &fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    match unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Refuses: only Linux filesystems are asked to share blocks.
#[cfg(not(target_os = "linux"))]
fn clone_file(_from: &fs::File, _to: &fs::File) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Returns `path` with `suffix` added to its name.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn create_private(path: &Path) -> Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(upgrade_err("create the backup file"))
}

/// Removes a temporary backup and what SQLite keeps beside it.
fn remove_tmp(tmp: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(beside(tmp, suffix));
    }
}

/// Removes the temporary backups an interrupted upgrade left.
fn sweep_tmp(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with(TMP_PREFIX)
            && entry.file_type().is_ok_and(|t| t.is_file());
        if ours && fs::remove_file(entry.path()).is_ok() {
            tracing::info!(path = %entry.path().display(), "removed an unfinished store backup");
        }
    }
}

/// Clones the database and its WAL into `tmp`, returning whether the filesystem could.
fn clone_store(db: &Path, held: &fs::File, tmp: &Path, hooks: &Hooks) -> Result<bool> {
    #[cfg(test)]
    if hooks.no_clone {
        return Ok(false);
    }
    #[cfg(not(test))]
    let _ = hooks;
    let main = create_private(tmp)?;
    let wal = match fs::File::open(beside(db, "-wal")) {
        Ok(wal) => Some(wal),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(upgrade_err("open the store's WAL")(e)),
    };
    let cloned = clone_file(held, &main).and_then(|()| match &wal {
        Some(wal) if wal.metadata()?.len() > 0 => {
            let to = create_private(&beside(tmp, "-wal")).map_err(std::io::Error::other)?;
            clone_file(wal, &to)
        }
        _ => Ok(()),
    });
    if let Err(e) = cloned {
        tracing::debug!(error = %e, "the store cannot be cloned here");
        remove_tmp(tmp);
        return Ok(false);
    }
    expect_same(db, FileId::of(&held.metadata()?), "the database")?;
    Ok(true)
}

/// Copies every page of the database into `tmp`, returning the rows it must hold.
fn copy_store(db: &Path, db_id: FileId, tmp: &Path, hooks: &Hooks) -> Result<(i64, i64, i64)> {
    drop(create_private(tmp)?);
    let src = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    src.busy_timeout(BUSY_TIMEOUT)?;
    expect_same(db, db_id, "the database")?;
    let mut dst = Connection::open(tmp)?;
    #[cfg(test)]
    if let Some(pages) = hooks.backup_max_pages {
        let _: i64 = dst.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |r| {
            r.get(0)
        })?;
    }
    src.execute_batch("BEGIN")?;
    let expected = counts(&src)?;
    {
        let backup = Backup::new(&src, &mut dst)?;
        loop {
            let step = backup.step(COPY_PAGES)?;
            let at = backup.progress();
            let done = i64::from(at.pagecount - at.remaining) * 100;
            let percent = done / i64::from(at.pagecount.max(1));
            hooks.progress.tell(UpgradeStep::BackingUp {
                percent: u8::try_from(percent).ok(),
            });
            match step {
                StepResult::Done => break,
                StepResult::More => {}
                other => {
                    return Err(StoreError::Upgrade(format!(
                        "the backup could not read the store ({other:?})"
                    )))
                }
            }
        }
    }
    src.execute_batch("COMMIT")?;
    Ok(expected)
}

/// Makes a backup one self-contained file and syncs it.
fn settle_backup(tmp: &Path) -> Result<()> {
    let conn = Connection::open(tmp)?;
    let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(StoreError::Upgrade(format!(
            "the backup stayed in journal mode {mode}"
        )));
    }
    conn.close().map_err(|(_, e)| StoreError::Sqlite(e))?;
    fs::File::open(tmp)
        .and_then(|f| f.sync_all())
        .map_err(upgrade_err("sync the backup file"))
}

/// Backs the database up into a verified temporary file: a clone, else a copy when `must_copy`.
fn backup_and_verify(
    db: &Path,
    (held, db_id): (&fs::File, FileId),
    dir: &Path,
    version: i64,
    must_copy: bool,
    hooks: &Hooks,
) -> Result<Option<PathBuf>> {
    let tmp = dir.join(format!("{TMP_PREFIX}{}-{}.db", std::process::id(), nanos()));
    let result = (|| -> Result<bool> {
        hooks
            .progress
            .tell(UpgradeStep::BackingUp { percent: None });
        let expected = if clone_store(db, held, &tmp, hooks)? {
            None
        } else if must_copy {
            Some(copy_store(db, db_id, &tmp, hooks)?)
        } else {
            return Ok(false);
        };
        settle_backup(&tmp)?;
        fail_at!(hooks, AfterBackup);
        #[cfg(test)]
        if hooks.fault == Some(Fault::CorruptBackup) {
            let len = fs::metadata(&tmp)?.len();
            fs::OpenOptions::new()
                .write(true)
                .open(&tmp)?
                .set_len(len / 2)?;
        }
        hooks.progress.tell(UpgradeStep::CheckingBackup);
        verify(&tmp, version, expected)?;
        Ok(true)
    })();
    match result {
        Ok(true) => Ok(Some(tmp)),
        Ok(false) => Ok(None),
        Err(e) => {
            remove_tmp(&tmp);
            Err(e)
        }
    }
}

/// Returns whether a database file has a header and exactly the pages it names.
fn is_whole(path: &Path) -> bool {
    let mut header = [0u8; 100];
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    if file.read_exact(&mut header).is_err() || !header.starts_with(b"SQLite format 3\0") {
        return false;
    }
    let page = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        size => u64::from(size),
    };
    let pages = u32::from_be_bytes([header[28], header[29], header[30], header[31]]);
    file.metadata()
        .is_ok_and(|m| m.len() == page * u64::from(pages))
}

/// Verifies a backup on a fresh read-only connection, reading a copy (`expected` rows) whole.
fn verify(path: &Path, version: i64, expected: Option<(i64, i64, i64)>) -> Result<()> {
    if !is_whole(path) {
        return Err(StoreError::Upgrade("the backup is cut short".into()));
    }
    let check = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let found = read_version(&check)?;
    if found != version {
        return Err(StoreError::Upgrade(format!(
            "the backup is at schema v{found}, not v{version}"
        )));
    }
    if let Some(expected) = expected {
        let integrity: Vec<String> = check
            .prepare("PRAGMA integrity_check")?
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        if integrity != ["ok"] {
            return Err(StoreError::Upgrade(format!(
                "the backup failed its integrity check: {}",
                integrity.join("; ")
            )));
        }
        let got = counts(&check)?;
        if got != expected {
            return Err(StoreError::Upgrade(format!(
                "the backup holds {got:?} rows, the store {expected:?}"
            )));
        }
    }
    let mode = fs::metadata(path)?.mode() & 0o777;
    if mode != 0o600 {
        return Err(StoreError::Upgrade(format!("the backup is mode {mode:o}")));
    }
    Ok(())
}

/// Publishes a verified temporary backup without replacing an existing file.
fn publish(tmp: &Path, published: &Path, hooks: &Hooks) -> Result<()> {
    fs::hard_link(tmp, published).map_err(upgrade_err("publish the backup"))?;
    fs::remove_file(tmp).map_err(upgrade_err("remove the temporary backup name"))?;
    if let Some(dir) = published.parent() {
        sync_dir(dir, hooks, "sync backups")?;
    }
    Ok(())
}

/// Returns whether a database without a schema version holds nothing at all.
fn holds_nothing(conn: &Connection) -> Result<bool> {
    let others: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE name <> 'schema_version' AND substr(name, 1, 7) <> 'sqlite_'",
        [],
        |r| r.get(0),
    )?;
    if others > 0 {
        return Ok(false);
    }
    let has_version_table: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version')",
        [],
        |r| r.get(0),
    )?;
    if !has_version_table {
        return Ok(true);
    }
    let rows: i64 = conn.query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))?;
    Ok(rows == 0)
}

/// Runs the preflight on an existing database file.
pub(crate) fn run(db: &Path, hooks: &Hooks) -> Result<Outcome> {
    #[cfg(test)]
    if let Ok(mut runs) = RUNS.lock() {
        runs.push(db.to_owned());
    }
    hooks.progress.tell(UpgradeStep::Waiting);
    let lock = upgrade_lock(db, false, hooks)?;
    let db_id = id_of_path(db, "the database")?;
    let held = fs::File::open(db).map_err(upgrade_err("open the database"))?;
    if FileId::of(&held.metadata()?) != db_id {
        return Err(StoreError::Upgrade(
            "the database was replaced while it was opened; refusing to upgrade".into(),
        ));
    }
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    expect_same(db, db_id, "the database")?;
    conn.execute_batch("BEGIN DEFERRED")?;
    let version = read_version(&conn)?;
    #[cfg(test)]
    if let Some(after) = hooks.after_initial_version {
        after(db);
    }
    if version == 0 {
        if holds_nothing(&conn)? {
            return Ok(Outcome::Fresh);
        }
        return Err(StoreError::Upgrade(format!(
            "{} holds data but no schema version this app recognises; it was left untouched. \
             Move it aside to start a new store, or restore a backup",
            db.display()
        )));
    }
    if version > SCHEMA_VERSION {
        return Err(StoreError::SchemaTooNew {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    if version == SCHEMA_VERSION {
        return Ok(Outcome::Current {
            backup: recorded_backup(&conn)?,
        });
    }
    conn.execute_batch("ROLLBACK")?;
    conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = reserved(&conn, db, (&held, db_id), hooks);
    if matches!(result, Ok(Outcome::Migrated { .. })) {
        hooks.progress.tell(UpgradeStep::Saving);
    }
    let out = match result {
        Ok(outcome) => match conn.execute_batch("COMMIT") {
            Ok(()) => Ok(outcome),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e.into())
            }
        },
        Err(e) => {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(e)
        }
    };
    drop(conn);
    drop(held);
    drop(lock);
    out
}

/// Returns the published backups of `db`, newest first.
fn published_backups(db: &Path) -> Vec<PathBuf> {
    let Some(dir) = db.parent().map(|p| p.join(BACKUP_DIR)) else {
        return Vec::new();
    };
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let prefix = format!("{}-v", stem_of(db));
    let mut found: Vec<((u64, u128), PathBuf)> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|entry| {
            let name = entry.file_name();
            let rest = name.to_str()?.strip_prefix(&prefix)?.strip_suffix(".db")?;
            let parts: Vec<u128> = rest
                .split('-')
                .map(|p| p.parse().ok())
                .collect::<Option<_>>()?;
            let [_, secs, _, nanos] = parts[..] else {
                return None;
            };
            Some(((u64::try_from(secs).ok()?, nanos), entry.path()))
        })
        .collect();
    found.sort_by_key(|(made, _)| std::cmp::Reverse(*made));
    found.into_iter().map(|(_, path)| path).collect()
}

fn stem_of(db: &Path) -> String {
    db.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store".into())
}

/// Whether `path` opens as a database and passes SQLite's quick check.
fn is_intact(path: &Path) -> bool {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|c| c.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)))
    .is_ok_and(|result| result == "ok")
}

/// The newest published backup of `db` that is intact.
pub(super) fn newest_intact_backup(db: &Path) -> Option<PathBuf> {
    published_backups(db).into_iter().find(|p| is_intact(p))
}

/// Removes the backups of `db` beyond the newest whole ones, without reading them through.
pub(super) fn prune_backups(db: &Path) {
    let mut kept = 0;
    for path in published_backups(db) {
        if kept < BACKUPS_KEPT {
            if is_whole(&path) {
                kept += 1;
            }
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => tracing::info!(path = %path.display(), "removed an old store backup"),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "could not remove an old backup")
            }
        }
    }
}

/// The body of [`run`] under the reservation: recheck, back up, publish, migrate.
fn reserved(
    conn: &Connection,
    db: &Path,
    (held, db_id): (&fs::File, FileId),
    hooks: &Hooks,
) -> Result<Outcome> {
    let version = read_version(conn)?;
    if version == SCHEMA_VERSION {
        return Ok(Outcome::Current {
            backup: recorded_backup(conn)?,
        });
    }
    if !(1..SCHEMA_VERSION).contains(&version) {
        return Err(StoreError::Upgrade(format!(
            "unexpected schema v{version} under the reservation"
        )));
    }
    fail_at!(hooks, AfterReserve);
    #[cfg(test)]
    std::thread::sleep(hooks.hold);
    #[cfg(test)]
    if let Some(swap) = hooks.before_backup {
        swap(db);
    }
    let (dir, dir_id) = private_backup_dir(db, hooks)?;
    sweep_tmp(&dir);
    let must_copy = rebuilds_rows(version, SCHEMA_VERSION);
    let tmp = backup_and_verify(db, (held, db_id), &dir, version, must_copy, hooks)?;
    let backup = match tmp {
        Some(tmp) => Some(publish_backup(db, (&dir, dir_id), &tmp, version, hooks)?),
        None => None,
    };
    expect_same(db, db_id, "the database")?;
    hooks.note("migrate");
    migrate_locked(conn, true, &|version| {
        hooks.progress.tell(UpgradeStep::Migrating { version });
    })?;
    if let Some(backup) = &backup {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![PRE_V4_BACKUP_KEY, backup.display().to_string()],
        )?;
    }
    fail_at!(hooks, BeforeCommit);
    tracing::info!(
        from = version,
        to = SCHEMA_VERSION,
        backup = backup.is_some(),
        "store upgraded"
    );
    Ok(Outcome::Migrated {
        from: version,
        backup,
    })
}

/// Gives a verified temporary backup its published name and returns it.
fn publish_backup(
    db: &Path,
    (dir, dir_id): (&Path, FileId),
    tmp: &Path,
    version: i64,
    hooks: &Hooks,
) -> Result<PathBuf> {
    #[cfg(test)]
    if hooks.fault == Some(Fault::AfterVerify) {
        remove_tmp(tmp);
        return Err(StoreError::Upgrade("injected failure: AfterVerify".into()));
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let published = dir.join(format!(
        "{}-v{version}-{secs}-{}-{}.db",
        stem_of(db),
        std::process::id(),
        nanos()
    ));
    #[cfg(test)]
    if let Some(swap) = hooks.before_publish {
        swap(dir);
    }
    let published_ok = expect_same(dir, dir_id, "the backup directory")
        .and_then(|()| publish(tmp, &published, hooks));
    if let Err(e) = published_ok {
        remove_tmp(tmp);
        return Err(e);
    }
    expect_same(dir, dir_id, "the backup directory")?;
    Ok(published)
}

#[cfg(any(test, feature = "test-support"))]
const EVENTS: i64 = 60;

/// Builds a real store at schema `version` as a test fixture.
#[cfg(any(test, feature = "test-support"))]
pub fn create_old_store(path: &Path, version: i64) {
    let dir = path.parent().expect("parent");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .expect("dir");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .expect("db file");
    let conn = Connection::open(path).expect("open");
    let _: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .expect("wal");
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL)")
        .expect("version table");
    conn.execute_batch("PRAGMA foreign_keys = OFF")
        .expect("foreign keys off");
    conn.execute_batch("BEGIN IMMEDIATE").expect("begin");
    super::migrate_locked_to(&conn, 0, version).expect("old schema");
    conn.execute_batch(
        "INSERT INTO threads (id, title, cwd, created_at, updated_at, active_provider_thread)
             VALUES ('t1', 'first', '/w', 1, 2, NULL), ('t2', 'second', '/w', 3, 4, NULL);
         INSERT INTO provider_threads (id, thread_id, driver, model, native_id, created_at, updated_at)
             VALUES ('p1', 't1', 'claude', 'opus', 'native-1', 1, 2),
                    ('p2', 't2', 'agy', 'gemini', NULL, 3, 4);
         UPDATE threads SET active_provider_thread = 'p1' WHERE id = 't1';",
    )
    .expect("rows");
    for i in 0..EVENTS {
        let (thread, provider) = if i % 2 == 0 {
            ("t1", "p1")
        } else {
            ("t2", "p2")
        };
        let pt = if i % 3 == 0 { None } else { Some(provider) };
        conn.execute(
            "INSERT INTO events (thread_id, provider_thread_id, at, envelope_json)
             VALUES (?1, ?2, ?3, '{}')",
            rusqlite::params![thread, pt, i],
        )
        .expect("event");
    }
    if version >= 2 {
        conn.execute_batch("INSERT INTO meta (key, value) VALUES ('open_threads', '[\"t1\"]')")
            .expect("meta");
    }
    conn.execute_batch("COMMIT").expect("commit");
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .expect("checkpoint");
}

#[cfg(test)]
mod tests {
    use super::create_old_store as fixture;
    use super::*;
    use crate::store::{migrate_locked_to, migrate_with, Store};
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    fn db_in(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("agent-terminal").join("threads.db")
    }

    fn read_only(path: &Path) -> Connection {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("read-only")
    }

    fn has_table(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |r| r.get(0),
        )
        .expect("sqlite_master")
    }

    /// Returns the published backups and temporary files in the backup directory.
    fn backups(db: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let dir = db.parent().expect("parent").join(BACKUP_DIR);
        let (mut done, mut tmp) = (Vec::new(), Vec::new());
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".tmp-"))
            {
                tmp.push(p);
            } else {
                done.push(p);
            }
        }
        done.sort();
        (done, tmp)
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).expect("stat").mode() & 0o777
    }

    /// Checks that everything the fixture held is still there.
    fn assert_preserved(path: &Path) {
        let s = Store::open(path).expect("open");
        let titles: Vec<String> = s
            .list_threads(true)
            .expect("list")
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(titles, vec!["second", "first"]);
        let pts = s.provider_threads("t1").expect("pts");
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].native_id.as_deref(), Some("native-1"));
        assert_eq!(
            s.active_provider_thread("t1").expect("active").as_deref(),
            Some("p1")
        );
        assert_eq!(
            s.thread_with_native_id("claude", "native-1").expect("q"),
            Some("t1".to_owned())
        );
        let (events, linked): (i64, i64) = s
            .conn
            .query_row(
                "SELECT COUNT(*), COUNT(provider_thread_id) FROM events",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("events");
        assert_eq!((events, linked), (EVENTS, EVENTS - EVENTS / 3));
        let broken: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .expect("fk check");
        assert_eq!(broken, 0, "foreign keys hold");
        let ok: String = s
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .expect("integrity");
        assert_eq!(ok, "ok");
        assert_eq!(read_version(&s.conn).expect("version"), SCHEMA_VERSION);
        for table in crate::store::delegation::V4_TABLES {
            assert!(has_table(&s.conn, table), "{table} exists");
        }
        for table in crate::store::schema_v11::V11_TABLES {
            assert!(has_table(&s.conn, table), "{table} exists");
        }
    }

    #[test]
    fn a_fresh_install_is_created_at_v4_without_a_backup() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        let s = Store::open(&db).expect("open");
        assert_eq!(read_version(&s.conn).expect("version"), SCHEMA_VERSION);
        assert_eq!(s.meta(PRE_V4_BACKUP_KEY).expect("meta"), None);
        assert!(!db.parent().expect("p").join(BACKUP_DIR).exists());
        drop(s);
        assert_eq!(
            run(&db, &Hooks::default()).expect("preflight"),
            Outcome::Current { backup: None }
        );
    }

    #[test]
    fn a_fresh_creator_committing_during_inspection_is_not_an_unknown_database() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        super::super::create_private_dir(db.parent().expect("parent")).expect("directory");
        let conn = Connection::open(&db).expect("empty database");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("wal");
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL)")
            .expect("fresh creator's first step");
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).expect("mode");
        drop(conn);
        let hooks = Hooks {
            after_initial_version: Some(|db| {
                let creator = Connection::open(db).expect("concurrent creator");
                migrate_with(&creator, true).expect("creator commits complete schema");
            }),
            ..Hooks::default()
        };
        assert!(matches!(run(&db, &hooks), Ok(Outcome::Fresh)));
        assert_eq!(
            read_version(&read_only(&db)).expect("committed version"),
            SCHEMA_VERSION
        );
        assert!(matches!(
            run(&db, &Hooks::default()),
            Ok(Outcome::Current { .. })
        ));
    }

    #[test]
    fn older_stores_migrate_to_current_keeping_threads_events_and_refs() {
        for version in 1..SCHEMA_VERSION {
            let dir = tempfile::tempdir().expect("tmp");
            let db = db_in(&dir);
            fixture(&db, version);
            let bdir = db.parent().expect("p").join(BACKUP_DIR);
            fs::create_dir(&bdir).expect("backups");
            fs::set_permissions(&bdir, fs::Permissions::from_mode(0o755)).expect("chmod");

            assert_preserved(&db);
            let s = Store::open(&db).expect("open");
            if version >= 2 {
                assert_eq!(
                    s.meta("open_threads").expect("meta").as_deref(),
                    Some("[\"t1\"]")
                );
            }
            let recorded = s.meta(PRE_V4_BACKUP_KEY).expect("meta");
            let (done, tmp) = backups(&db);
            if !rebuilds_rows(version, SCHEMA_VERSION) && done.is_empty() {
                assert_eq!(
                    recorded, None,
                    "v{version}: nothing it could copy was changed"
                );
                assert!(tmp.is_empty());
                continue;
            }
            let recorded = recorded.expect("the backup is recorded");
            assert_eq!(done, vec![PathBuf::from(&recorded)], "v{version}");
            assert!(tmp.is_empty());
            let backup = PathBuf::from(recorded);
            assert_eq!(mode(&backup), 0o600);
            assert_eq!(mode(&bdir), 0o700);
            let b = read_only(&backup);
            assert_eq!(read_version(&b).expect("v"), version, "the preimage");
            assert_eq!(counts(&b).expect("counts"), (2, 2, EVENTS));
            let journal: String = b
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .expect("journal");
            assert_eq!(journal, "delete", "a self-contained file");
            assert_eq!(has_table(&b, "delegation_roots"), version >= 4);
        }
    }

    /// Checks that a v10 store is backed up and upgraded keeping its tables.
    #[test]
    fn a_v10_store_is_backed_up_and_upgraded_keeping_its_tables() {
        let cloning = cloning_dir();
        let clones = cloning.is_some();
        let dir = cloning.unwrap_or_else(|| tempfile::tempdir().expect("tmp"));
        let db = db_in(&dir);
        fixture(&db, 10);
        let objects = |c: &Connection| -> Vec<(String, String, Option<String>)> {
            c.prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
                .expect("prepare")
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let before = objects(&read_only(&db));

        assert!(matches!(
            run(&db, &Hooks::default()).expect("preflight"),
            Outcome::Migrated { from: 10, .. }
        ));
        assert_preserved(&db);

        let after = objects(&read_only(&db));
        let changed = [
            "delegation_event_links_worker",
            "delegation_workers_driver",
            "delegation_workers_state",
        ];
        for object in before.iter().filter(|o| !changed.contains(&o.1.as_str())) {
            if object.1 == "threads" {
                let sql = after
                    .iter()
                    .find(|o| o.1 == "threads")
                    .and_then(|o| o.2.clone())
                    .expect("threads");
                assert!(sql.contains("pin_rank"), "{sql}");
                continue;
            }
            if object.1 == "delegation_workers" {
                let loosened = object.2.as_deref().map(|sql| {
                    sql.replace(
                        "CHECK (depth BETWEEN 0 AND 2)",
                        "CHECK (depth BETWEEN 0 AND 255)",
                    )
                });
                let sql = after
                    .iter()
                    .find(|o| o.1 == "delegation_workers")
                    .and_then(|o| o.2.clone());
                let kept = loosened.expect("workers");
                let kept = kept.split_once("CHECK (depth").expect("depth check").0;
                let sql = sql.expect("workers");
                assert!(sql.starts_with(kept), "{sql}");
                assert!(sql.contains("CHECK (depth BETWEEN 0 AND 255)"), "{sql}");
                assert!(
                    sql.contains("wake TEXT NOT NULL DEFAULT 'needs_me'"),
                    "{sql}"
                );
                continue;
            }
            if object.1 == "delegation_messages" {
                let widened = object
                    .2
                    .as_deref()
                    .map(|sql| sql.replace("'reply'))", "'reply', 'blocked', 'failure'))"));
                let sql = after
                    .iter()
                    .find(|o| o.1 == "delegation_messages")
                    .and_then(|o| o.2.clone());
                assert_eq!(sql, widened);
                continue;
            }
            assert!(after.contains(object), "{object:?} is kept as it was");
        }
        let s = Store::open(&db).expect("open");
        let recorded = s.meta(PRE_V4_BACKUP_KEY).expect("meta");
        assert_eq!(recorded.is_some(), clones, "a clone, or no copy");
        if let Some(recorded) = recorded {
            let b = read_only(Path::new(&recorded));
            assert_eq!(read_version(&b).expect("v"), 10, "the preimage");
            assert_eq!(counts(&b).expect("counts"), (2, 2, EVENTS));
            assert!(!has_table(&b, "thread_tags"));
            let ok: String = b
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .expect("integrity");
            assert_eq!(ok, "ok");
        }
        for table in crate::store::schema_v11::V11_TABLES {
            let rows: i64 = s
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .expect("count");
            assert_eq!(rows, 0, "{table} starts empty");
        }
        let pinned: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE pin_rank IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .expect("pins");
        assert_eq!(pinned, 0, "no thread is pinned by the upgrade");
    }

    #[test]
    fn v4_is_strictly_additive_over_v3() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let objects = |c: &Connection| -> Vec<(String, String, Option<String>)> {
            c.prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
                .expect("prepare")
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .expect("query")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        let before = objects(&read_only(&db));
        {
            let c = Connection::open(&db).expect("open");
            super::super::migrate_locked_to(&c, 3, 4).expect("v4");
        }
        let after = objects(&read_only(&db));
        let added: Vec<_> = after.iter().filter(|o| !before.contains(o)).collect();
        assert!(
            before.iter().all(|o| after.contains(o)),
            "no v3 object changed or went"
        );
        assert!(
            added
                .iter()
                .all(|(_, name, _)| name.starts_with("delegation_")
                    || name.starts_with("sqlite_autoindex_delegation_")),
            "only delegation objects are added: {added:?}"
        );
        assert!(added
            .iter()
            .filter(|(kind, ..)| kind == "trigger")
            .all(|(_, _, sql)| sql.as_deref().is_some_and(|s| s.contains("ON delegation_"))));
    }

    #[test]
    fn each_injected_failure_leaves_the_schema_untouched_and_a_retry_migrates() {
        for fault in [
            Fault::AfterReserve,
            Fault::AfterBackup,
            Fault::CorruptBackup,
            Fault::AfterVerify,
            Fault::BeforeCommit,
        ] {
            let dir = tempfile::tempdir().expect("tmp");
            let db = db_in(&dir);
            fixture(&db, 3);
            let hooks = Hooks {
                fault: Some(fault),
                ..Hooks::default()
            };
            let failed = Store::open_with(&db, &hooks);
            assert!(failed.is_err(), "{fault:?}");
            {
                let c = read_only(&db);
                assert_eq!(read_version(&c).expect("v"), 3, "{fault:?}");
                assert!(!has_table(&c, "delegation_roots"), "{fault:?}");
                assert_eq!(counts(&c).expect("counts"), (2, 2, EVENTS), "{fault:?}");
                let ok: String = c
                    .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                    .expect("ic");
                assert_eq!(ok, "ok");
            }
            let (done, tmp) = backups(&db);
            assert!(tmp.is_empty(), "{fault:?}: no temporary file is left");
            let orphan = if fault == Fault::BeforeCommit {
                assert_eq!(done.len(), 1, "a published backup is retained");
                Some(done[0].clone())
            } else {
                assert!(done.is_empty(), "{fault:?}: nothing published");
                None
            };
            assert_preserved(&db);
            let s = Store::open(&db).expect("open");
            let recorded = PathBuf::from(s.meta(PRE_V4_BACKUP_KEY).expect("m").expect("set"));
            if let Some(orphan) = orphan {
                assert_ne!(recorded, orphan, "the orphan is not reused");
                assert!(orphan.exists(), "the orphan is retained");
                assert_eq!(read_version(&read_only(&orphan)).expect("v"), 3);
                assert_eq!(backups(&db).0.len(), 2);
            }
        }
    }

    #[test]
    fn an_upgrade_removes_no_backup_and_pruning_keeps_the_newest_two_whole_ones() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let backup_dir = db.parent().expect("p").join(BACKUP_DIR);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&backup_dir)
            .expect("backups");
        let put = |name: &str, intact: bool| {
            let path = backup_dir.join(name);
            if intact {
                fs::copy(&db, &path).expect("copy");
            } else {
                fs::write(&path, "damaged ".repeat(600)).expect("write");
            }
            path
        };
        let oldest = put("threads-v1-100-7-100.db", true);
        let older = put("threads-v2-200-7-200.db", true);
        let previous = put("threads-v3-300-7-300.db", true);
        let damaged = put("threads-v3-400-7-400.db", false);
        let others = [
            put("other-v1-100-7-100.db", true),
            put("threads-mine.db", true),
        ];
        let unfinished = put(".tmp-7-1.db", true);

        let failing = Hooks {
            fault: Some(Fault::BeforeCommit),
            ..Hooks::default()
        };
        assert!(Store::open_with(&db, &failing).is_err());
        for path in [&oldest, &older, &previous, &damaged] {
            assert!(path.exists(), "{}", path.display());
        }
        let orphan = published_backups(&db)[0].clone();

        let s = Store::open(&db).expect("migrated");
        let recorded = PathBuf::from(s.meta(PRE_V4_BACKUP_KEY).expect("m").expect("set"));
        assert!(recorded.exists() && orphan.exists());
        for path in [&oldest, &older, &previous, &damaged] {
            assert!(path.exists(), "{}", path.display());
        }
        prune_backups(&db);
        assert_eq!(published_backups(&db), vec![recorded, orphan]);
        for path in [&oldest, &older, &previous, &damaged] {
            assert!(!path.exists(), "{}", path.display());
        }
        for path in others {
            assert!(path.exists(), "{}", path.display());
        }
        assert!(!unfinished.exists(), "an interrupted upgrade's leftover");
    }

    /// Returns a directory whose filesystem can clone files, or says why the test is skipped.
    fn cloning_dir() -> Option<tempfile::TempDir> {
        let exe = std::env::current_exe().expect("test binary");
        let dir = tempfile::tempdir_in(exe.parent().expect("target")).expect("tmp");
        let from = dir.path().join("from");
        fs::write(&from, [1u8; 8192]).expect("write");
        let to = fs::File::create(dir.path().join("to")).expect("create");
        match clone_file(&fs::File::open(&from).expect("open"), &to) {
            Ok(()) => Some(dir),
            Err(e) => {
                eprintln!("skipped: {} cannot clone files ({e})", dir.path().display());
                None
            }
        }
    }

    /// Runs the upgrade of `db` and returns its outcome and the steps it told.
    fn steps_of(db: &Path, hooks: Hooks) -> (Result<Outcome>, Vec<UpgradeStep>) {
        let steps = Arc::new(Mutex::new(Vec::new()));
        let told = steps.clone();
        let hooks = hooks.telling(move |step| told.lock().expect("steps").push(step));
        let outcome = run(db, &hooks);
        let steps = steps.lock().expect("steps").clone();
        (outcome, steps)
    }

    #[test]
    fn a_cloned_backup_holds_the_wal_only_rows_and_is_one_file() {
        let Some(dir) = cloning_dir() else { return };
        let db = db_in(&dir);
        fixture(&db, 13);
        let writer = Connection::open(&db).expect("writer");
        writer
            .pragma_update(None, "wal_autocheckpoint", 0)
            .expect("no autocheckpoint");
        writer
            .execute(
                "INSERT INTO events (thread_id, at, envelope_json) VALUES ('t1', 1, '{}')",
                [],
            )
            .expect("insert");

        let (outcome, steps) = steps_of(&db, Hooks::default());
        let Ok(Outcome::Migrated {
            from: 13,
            backup: Some(backup),
        }) = outcome
        else {
            panic!("{outcome:?}");
        };
        assert!(
            !steps
                .iter()
                .any(|s| matches!(s, UpgradeStep::BackingUp { percent: Some(_) })),
            "no page was copied: {steps:?}"
        );
        assert_eq!(backups(&db), (vec![backup.clone()], Vec::new()));
        assert_eq!(mode(&backup), 0o600);
        let b = read_only(&backup);
        assert_eq!(read_version(&b).expect("v"), 13);
        assert_eq!(counts(&b).expect("counts"), (2, 2, EVENTS + 1));
        let ok: String = b
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .expect("integrity");
        assert_eq!(ok, "ok");
        drop(writer);
    }

    #[test]
    fn a_clone_cut_short_is_refused_and_the_store_left_alone() {
        let Some(dir) = cloning_dir() else { return };
        let db = db_in(&dir);
        fixture(&db, 13);
        let hooks = Hooks {
            fault: Some(Fault::CorruptBackup),
            ..Hooks::default()
        };
        assert!(run(&db, &hooks).is_err());
        assert_eq!(read_version(&read_only(&db)).expect("v"), 13);
        assert_eq!(backups(&db), (Vec::new(), Vec::new()));
    }

    #[test]
    fn steps_that_keep_every_row_are_never_preceded_by_a_copy() {
        for version in [11, 12, 13] {
            let dir = tempfile::tempdir().expect("tmp");
            let db = db_in(&dir);
            fixture(&db, version);
            let hooks = Hooks {
                no_clone: true,
                ..Hooks::default()
            };
            let (outcome, steps) = steps_of(&db, hooks);
            assert_eq!(
                outcome.expect("upgraded"),
                Outcome::Migrated {
                    from: version,
                    backup: None
                }
            );
            let mut expected = vec![
                UpgradeStep::Waiting,
                UpgradeStep::BackingUp { percent: None },
            ];
            expected.extend(
                (version + 1..=SCHEMA_VERSION).map(|version| UpgradeStep::Migrating { version }),
            );
            expected.push(UpgradeStep::Saving);
            assert_eq!(steps, expected);
            assert_eq!(backups(&db), (Vec::new(), Vec::new()));
            assert_preserved(&db);
        }
    }

    #[test]
    fn a_step_that_rebuilds_rows_is_preceded_by_a_copy_that_tells_its_progress() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 9);
        let hooks = Hooks {
            no_clone: true,
            ..Hooks::default()
        };
        let (outcome, steps) = steps_of(&db, hooks);
        assert!(matches!(
            outcome,
            Ok(Outcome::Migrated {
                backup: Some(_),
                ..
            })
        ));
        assert!(steps.contains(&UpgradeStep::BackingUp { percent: Some(100) }));
        assert!(steps.contains(&UpgradeStep::CheckingBackup));
        assert_eq!(steps.last(), Some(&UpgradeStep::Saving));
    }

    /// Checks that a step keeping every row leaves the pages of the events table as they were.
    #[test]
    fn the_newest_steps_leave_the_events_pages_untouched() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 11);
        {
            let conn = Connection::open(&db).expect("open");
            conn.execute_batch("BEGIN").expect("begin");
            for i in 0..5000 {
                conn.execute(
                    "INSERT INTO events (thread_id, at, envelope_json) VALUES ('t1', ?1, ?2)",
                    rusqlite::params![i, "x".repeat(900)],
                )
                .expect("event");
            }
            conn.execute_batch("COMMIT").expect("commit");
        }
        let before = fs::read(&db).expect("read");
        assert!(matches!(
            run(&db, &Hooks::default()),
            Ok(Outcome::Migrated { .. })
        ));
        let conn = Connection::open(&db).expect("open");
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .expect("checkpoint");
        let after = fs::read(&db).expect("read");
        let changed = before
            .chunks(4096)
            .zip(after.chunks(4096))
            .filter(|(a, b)| a != b)
            .count();
        let pages = before.len() / 4096;
        assert!(pages > 1000, "{pages}");
        assert!(changed < 60, "{changed} of {pages} pages were rewritten");
    }

    #[test]
    fn only_an_older_store_needs_an_upgrade() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        assert!(!needs_upgrade(&db), "no store yet");
        fixture(&db, SCHEMA_VERSION - 1);
        assert!(needs_upgrade(&db));
        Store::upgrade(&db, |_| {}).expect("upgraded");
        assert!(!needs_upgrade(&db));
        assert_preserved(&db);
        fs::write(&db, "damaged ".repeat(600)).expect("write");
        assert!(!needs_upgrade(&db), "the open says what is wrong with it");
    }

    #[test]
    fn an_uncheckpointed_wal_writer_ends_up_in_the_backup() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let writer = Connection::open(&db).expect("writer");
        writer
            .pragma_update(None, "wal_autocheckpoint", 0)
            .expect("no autocheckpoint");
        writer.execute_batch("BEGIN").expect("begin");
        for i in 0..200 {
            writer
                .execute(
                    "INSERT INTO events (thread_id, at, envelope_json) VALUES ('t1', ?1, '{}')",
                    [i],
                )
                .expect("insert");
        }
        writer.execute_batch("COMMIT").expect("commit");
        let wal = PathBuf::from(format!("{}-wal", db.display()));
        assert!(
            fs::metadata(&wal).expect("wal").len() > 0,
            "frames in the WAL"
        );

        let s = Store::open(&db).expect("open");
        let backup = PathBuf::from(s.meta(PRE_V4_BACKUP_KEY).expect("m").expect("set"));
        let (_, _, events) = counts(&read_only(&backup)).expect("counts");
        assert_eq!(events, EVENTS + 200, "the WAL-only rows are in the backup");
        drop(writer);
    }

    #[test]
    fn publication_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().expect("tmp");
        let tmp = dir.path().join(".tmp-1.db");
        let target = dir.path().join("threads-v3-1.db");
        fs::write(&tmp, b"new").expect("tmp");
        fs::write(&target, b"kept").expect("target");
        let hooks = Hooks::default();
        assert!(matches!(
            publish(&tmp, &target, &hooks),
            Err(StoreError::Upgrade(_))
        ));
        assert_eq!(fs::read(&target).expect("read"), b"kept");
        assert!(
            tmp.exists(),
            "the source is left for the caller to clean up"
        );
        let fresh = dir.path().join("threads-v3-2.db");
        publish(&tmp, &fresh, &hooks).expect("publish");
        assert_eq!(fs::read(&fresh).expect("read"), b"new");
        assert!(!tmp.exists());
    }

    #[test]
    fn a_restart_reuses_the_recorded_backup_and_makes_no_new_one() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        drop(Store::open(&db).expect("upgrade"));
        let (first, _) = backups(&db);
        assert_eq!(first.len(), 1);
        let again = run(&db, &Hooks::default()).expect("preflight");
        assert_eq!(
            again,
            Outcome::Current {
                backup: Some(first[0].display().to_string())
            }
        );
        drop(Store::open(&db).expect("reopen"));
        assert_eq!(backups(&db).0, first);
    }

    #[test]
    fn a_newer_schema_is_refused_and_an_older_one_is_never_upgraded_unbacked() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        drop(Store::open(&db).expect("upgrade"));
        Connection::open(&db)
            .expect("open")
            .execute("INSERT INTO schema_version (version) VALUES (99)", [])
            .expect("bump");
        assert!(matches!(
            Store::open(&db),
            Err(StoreError::SchemaTooNew { found: 99, .. })
        ));

        let conn = Connection::open_in_memory().expect("mem");
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL)")
            .expect("t");
        conn.execute_batch("BEGIN").expect("b");
        migrate_locked_to(&conn, 0, 3).expect("v3");
        conn.execute_batch("COMMIT").expect("c");
        assert!(matches!(
            migrate_with(&conn, false),
            Err(StoreError::Upgrade(_))
        ));
        assert_eq!(read_version(&conn).expect("v"), 3);
    }

    #[test]
    fn two_concurrent_openers_migrate_once_and_share_the_backup() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let gate = Arc::new(Barrier::new(2));
        let openers: Vec<_> = (0..2)
            .map(|_| {
                let (db, gate) = (db.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    let hooks = Hooks {
                        hold: Duration::from_millis(300),
                        ..Hooks::default()
                    };
                    let s = Store::open_with(&db, &hooks).map_err(|e| e.to_string())?;
                    s.meta(PRE_V4_BACKUP_KEY).map_err(|e| e.to_string())
                })
            })
            .collect();
        let recorded: Vec<Option<String>> = openers
            .into_iter()
            .map(|h| h.join().expect("thread").expect("open"))
            .collect();
        assert!(recorded[0].is_some());
        assert_eq!(recorded[0], recorded[1], "both see the one backup");
        let (done, tmp) = backups(&db);
        assert_eq!((done.len(), tmp.len()), (1, 0));
        assert_preserved(&db);
    }

    const CHILD_DB: &str = "AGENT_KIT_PREFLIGHT_CHILD_DB";

    /// Runs the child half of the cross-process test.
    #[test]
    fn preflight_child_opener() {
        let Some(db) = std::env::var_os(CHILD_DB) else {
            return;
        };
        let hooks = Hooks {
            hold: Duration::from_millis(400),
            ..Hooks::default()
        };
        let s = Store::open_with(Path::new(&db), &hooks).expect("child open");
        let recorded = s.meta(PRE_V4_BACKUP_KEY).expect("meta").unwrap_or_default();
        println!("PREFLIGHT-BACKUP={recorded}");
    }

    #[test]
    fn two_opener_processes_migrate_once_and_share_the_backup() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let exe = std::env::current_exe().expect("test binary");
        let children: Vec<_> = (0..2)
            .map(|_| {
                Command::new(&exe)
                    .args([
                        "--exact",
                        "store::preflight::tests::preflight_child_opener",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env(CHILD_DB, &db)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn")
            })
            .collect();
        let recorded: Vec<String> = children
            .into_iter()
            .map(|c| {
                let out = c.wait_with_output().expect("wait");
                assert!(out.status.success(), "child failed");
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .find_map(|l| {
                        l.split_once("PREFLIGHT-BACKUP=")
                            .map(|(_, path)| path.to_owned())
                    })
                    .expect("the child reports its backup")
            })
            .collect();
        assert!(!recorded[0].is_empty());
        assert_eq!(recorded[0], recorded[1]);
        let (done, tmp) = backups(&db);
        assert_eq!(done, vec![PathBuf::from(&recorded[0])]);
        assert!(tmp.is_empty());
        assert_preserved(&db);
    }

    fn traced() -> (Hooks, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let trace = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hooks = Hooks {
            trace: Some(trace.clone()),
            ..Hooks::default()
        };
        (hooks, trace)
    }

    /// The schema is still the fixture's v3 and nothing was published.
    fn assert_untouched(db: &Path) {
        let c = read_only(db);
        assert_eq!(read_version(&c).expect("v"), 3);
        assert!(!has_table(&c, "delegation_roots"));
        assert_eq!(counts(&c).expect("counts"), (2, 2, EVENTS));
        let (done, tmp) = backups(db);
        assert!(done.is_empty() && tmp.is_empty(), "{done:?} {tmp:?}");
    }

    #[test]
    fn the_backup_directory_and_its_parent_are_synced_before_the_migration() {
        for precreated in [false, true] {
            let dir = tempfile::tempdir().expect("tmp");
            let db = db_in(&dir);
            fixture(&db, 3);
            if precreated {
                fs::create_dir(db.parent().expect("p").join(BACKUP_DIR)).expect("backups");
            }
            let (hooks, trace) = traced();
            Store::open_with(&db, &hooks).expect("open");
            let steps = trace.lock().expect("trace").clone();
            assert_eq!(
                steps,
                vec!["sync parent", "sync backups", "migrate"],
                "precreated={precreated}"
            );
        }
    }

    #[test]
    fn a_symlinked_database_is_resolved_once_and_its_real_directory_holds_the_backup() {
        let dir = tempfile::tempdir().expect("tmp");
        let real = db_in(&dir);
        fixture(&real, 3);
        let link_dir = dir.path().join("elsewhere");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&link_dir)
            .expect("dir");
        let link = link_dir.join("threads.db");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let s = Store::open(&link).expect("open through the link");
        let recorded = PathBuf::from(s.meta(PRE_V4_BACKUP_KEY).expect("m").expect("set"));
        assert!(recorded.is_absolute());
        assert_eq!(
            recorded.parent(),
            Some(
                fs::canonicalize(real.parent().expect("p"))
                    .expect("c")
                    .join(BACKUP_DIR)
                    .as_path()
            )
        );
        assert!(!link_dir.join(BACKUP_DIR).exists());
        assert!(fs::symlink_metadata(&link)
            .expect("l")
            .file_type()
            .is_symlink());
        assert_preserved(&real);
    }

    #[test]
    fn a_group_writable_store_directory_is_made_private_before_the_preflight() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let parent = db.parent().expect("p");
        treat_as_app_dir(parent);
        fs::set_permissions(parent, fs::Permissions::from_mode(0o770)).expect("chmod");
        let (hooks, trace) = traced();
        Store::open_with(&db, &hooks).expect("open");
        assert_eq!(mode(parent), 0o700);
        assert!(trace.lock().expect("t").contains(&"migrate".to_owned()));
    }

    #[test]
    fn an_unrelated_directory_named_agent_terminal_keeps_its_mode() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir
            .path()
            .join("projects")
            .join("agent-terminal")
            .join("threads.db");
        fixture(&db, 3);
        let parent = db.parent().expect("p");
        assert!(
            !is_app_dir(parent),
            "a name is not the app's state directory"
        );
        fs::set_permissions(parent, fs::Permissions::from_mode(0o775)).expect("chmod");
        drop(Store::open(&db).expect("open"));
        assert_eq!(mode(parent), 0o775, "never changed");
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).expect("chmod");
        drop(Store::open(&db).expect("reopen"));
        assert_eq!(mode(parent), 0o755, "not tightened after the open either");
        assert_preserved(&db);
    }

    #[test]
    fn a_group_writable_directory_the_user_chose_is_refused_and_left_as_it_was() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = dir.path().join("shared").join("threads.db");
        fixture(&db, 3);
        let parent = db.parent().expect("p");
        fs::set_permissions(parent, fs::Permissions::from_mode(0o777)).expect("chmod");
        let refused = Store::open(&db);
        assert!(
            matches!(&refused, Err(StoreError::Upgrade(why)) if why.contains("writable by other")),
            "{:?}",
            refused.err()
        );
        assert_eq!(mode(parent), 0o777, "never changed");
        assert_untouched(&db);
        fs::set_permissions(parent, fs::Permissions::from_mode(0o775)).expect("chmod");
        drop(Store::open(&db).expect("open"));
        assert_eq!(mode(parent), 0o775);
        assert_preserved(&db);
    }

    #[test]
    fn a_symlink_in_another_directory_of_the_users_leaves_that_directory_alone() {
        let dir = tempfile::tempdir().expect("tmp");
        let real = db_in(&dir);
        fixture(&real, 3);
        let link_dir = dir.path().join("projects");
        fs::create_dir(&link_dir).expect("dir");
        fs::set_permissions(&link_dir, fs::Permissions::from_mode(0o775)).expect("chmod");
        let link = link_dir.join("threads.db");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        drop(Store::open(&link).expect("open through the link"));
        assert_eq!(
            mode(&link_dir),
            0o775,
            "the symlink's directory is untouched"
        );
        assert!(!link_dir.join(BACKUP_DIR).exists());
        assert!(!link_dir.join("threads.db.upgrade-lock").exists());
        assert_preserved(&real);
    }

    #[test]
    fn a_table_named_like_sqlite_but_not_reserved_is_data_not_an_empty_store() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(db.parent().expect("p"))
            .expect("dir");
        {
            let c = Connection::open(&db).expect("open");
            c.execute_batch(
                "CREATE TABLE sqliteArchive (name TEXT); INSERT INTO sqliteArchive VALUES ('x');",
            )
            .expect("data");
        }
        let before = fs::read(&db).expect("bytes");
        let refused = Store::open(&db);
        assert!(
            matches!(&refused, Err(StoreError::Upgrade(why)) if why.contains("Move it aside")),
            "{:?}",
            refused.err()
        );
        assert_eq!(fs::read(&db).expect("bytes"), before);
    }

    #[test]
    fn a_database_replaced_during_the_reservation_is_never_backed_up_or_migrated() {
        fn swap(db: &Path) {
            let aside = db.with_extension("reserved");
            fs::rename(db, &aside).expect("move the reserved file aside");
            fs::copy(&aside, db).expect("another file under the name");
        }
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let hooks = Hooks {
            before_backup: Some(swap),
            ..Hooks::default()
        };
        let refused = Store::open_with(&db, &hooks);
        assert!(
            matches!(&refused, Err(StoreError::Upgrade(why)) if why.contains("replaced")),
            "{:?}",
            refused.err()
        );
        assert_untouched(&db.with_extension("reserved"));
        assert_untouched(&db);
    }

    #[test]
    fn a_swapped_backup_directory_is_refused_before_publication() {
        fn swap(dir: &Path) {
            let aside = dir.with_extension("checked");
            fs::rename(dir, &aside).expect("move backups aside");
            std::os::unix::fs::symlink(&aside, dir).expect("symlink in its place");
        }
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let hooks = Hooks {
            before_publish: Some(swap),
            ..Hooks::default()
        };
        let refused = Store::open_with(&db, &hooks);
        assert!(
            matches!(&refused, Err(StoreError::Upgrade(why)) if why.contains("symlink")),
            "{:?}",
            refused.err()
        );
        let c = read_only(&db);
        assert_eq!(read_version(&c).expect("v"), 3);
        assert!(!has_table(&c, "delegation_roots"));
        let aside = db.parent().expect("p").join("backups.checked");
        let left: Vec<_> = fs::read_dir(aside).expect("dir").flatten().collect();
        assert!(left.is_empty(), "nothing published: {left:?}");
        assert!(matches!(Store::open(&db), Err(StoreError::Upgrade(_))));
    }

    #[test]
    fn a_database_with_data_but_no_schema_version_is_refused_without_a_write() {
        for with_empty_version_table in [false, true] {
            let dir = tempfile::tempdir().expect("tmp");
            let db = db_in(&dir);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(db.parent().expect("p"))
                .expect("dir");
            {
                let c = Connection::open(&db).expect("open");
                c.execute_batch(
                    "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT);
                     INSERT INTO threads VALUES ('t1', 'someone else''s data');",
                )
                .expect("data");
                if with_empty_version_table {
                    c.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL)")
                        .expect("empty version table");
                }
            }
            let before = fs::read(&db).expect("bytes");
            let refused = Store::open(&db);
            assert!(
                matches!(&refused, Err(StoreError::Upgrade(why)) if why.contains("Move it aside")),
                "{:?}",
                refused.err()
            );
            assert_eq!(fs::read(&db).expect("bytes"), before, "not a byte written");
            let c = read_only(&db);
            let journal: String = c
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .expect("journal");
            assert_eq!(journal, "delete", "no WAL switch");
            assert!(!has_table(&c, "provider_threads"));
        }
    }

    #[test]
    fn the_effective_ids_are_known_and_are_what_the_system_says() {
        let said = |flag: &str| {
            let out = std::process::Command::new("id").arg(flag).output();
            let out = out.expect("id").stdout;
            String::from_utf8_lossy(&out).trim().parse::<u32>().ok()
        };
        assert!(said("-u").is_some() && said("-g").is_some());
        assert_eq!(effective_uid(), said("-u"));
        let shared = cfg!(target_os = "macos");
        assert_eq!(effective_gid(), said("-g").filter(|_| !shared));
    }

    #[test]
    fn a_folder_its_group_can_write_to_is_private_only_when_the_group_is_known_as_ours() {
        assert!(others_can_write(0o770, 20, None));
        assert!(others_can_write(0o770, 20, Some(21)));
        assert!(!others_can_write(0o770, 20, Some(20)));
        assert!(others_can_write(0o702, 20, Some(20)));
        assert!(!others_can_write(0o755, 20, None));
    }

    #[test]
    fn a_read_only_store_directory_refuses_the_upgrade_untouched() {
        if effective_uid() == Some(0) {
            return;
        }
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let parent = db.parent().expect("p").to_owned();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).expect("chmod");
        let refused = Store::open(&db);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).expect("chmod back");
        assert!(refused.is_err());
        assert_untouched(&db);
        Store::open(&db).expect("a writable directory upgrades");
    }

    #[test]
    fn a_full_disk_during_the_backup_refuses_the_upgrade_untouched() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let hooks = Hooks {
            no_clone: true,
            backup_max_pages: Some(1),
            ..Hooks::default()
        };
        let refused = Store::open_with(&db, &hooks);
        assert!(
            matches!(&refused, Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(f, _)))
                if f.code == rusqlite::ErrorCode::DiskFull),
            "{:?}",
            refused.err()
        );
        assert_untouched(&db);
        assert_preserved(&db);
    }

    #[test]
    fn a_relative_path_records_an_absolute_backup_path() {
        let dir = tempfile::tempdir().expect("tmp");
        let db = db_in(&dir);
        fixture(&db, 3);
        let cwd = std::env::current_dir().expect("cwd");
        let mut relative = PathBuf::new();
        for _ in cwd.components().skip(1) {
            relative.push("..");
        }
        relative.push(db.strip_prefix("/").expect("absolute"));
        assert!(relative.is_relative());
        let s = Store::open(&relative).expect("open");
        let recorded = PathBuf::from(s.meta(PRE_V4_BACKUP_KEY).expect("m").expect("set"));
        assert!(recorded.is_absolute(), "{}", recorded.display());
        assert!(recorded.exists());
    }
}
