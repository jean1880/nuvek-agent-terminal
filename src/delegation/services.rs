//! Narrow application services shared by the supervisor and its single store writer.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use agent_core::adapter::{Adapter, Driver};
use agent_core::catalog::CatalogModel;
use agent_core::delegation::{ErrorCode, ToolError};
use agent_kit::store::Store;
use agent_kit::store_writer::{StoreHandle, READ_FLUSH_WAIT};

use super::seam::{LocalFuture, ResolvedChild};
use crate::account_status::Snapshot;
use crate::config::Profile;
use crate::model_tags_file::TagsState;

/// The narrow app services the supervisor holds (built from `window::imp::threads`).
#[derive(Clone)]
pub(crate) struct AppServices {
    pub handle: StoreHandle,
    /// `None`: memory or test store; jobs run in place.
    pub store_path: Option<PathBuf>,
    pub app_pid: u32,
    pub bridge_command: PathBuf,
    pub profiles: Rc<dyn Fn() -> Vec<Profile>>,
    pub resolve: Rc<ResolveChild>,
    pub make_adapter: Rc<MakeAdapter>,
    pub tab_open_in: Rc<dyn Fn(&Path) -> bool>,
    pub report: Rc<dyn Fn(&str)>,
    /// Told of every event a worker's store receipt committed (its no-op sink reaches no
    /// window): what the window watches for there, such as a metered turn's cost.
    pub committed: Rc<dyn Fn(&agent_core::event::Event)>,
    /// A root's messages from its workers that it has not been shown may have changed in
    /// number (one committed, or a page showed some): the sidebars read the count again. Only
    /// a hint, at most once per pass of the main loop; never a turn, notice or prompt.
    pub reports_changed: Rc<dyn Fn()>,
    /// Settings → Agents → "Run worker commands without asking inside their sandbox", as it
    /// is now: read when a worker is spawned or restored.
    pub sandboxed_commands: Rc<dyn Fn() -> bool>,
    /// Models, tags and usage for `cross_agent_capabilities`.
    pub catalog: CatalogServices,
}

/// `cross_agent_capabilities` with `refresh` probes an agent only when its last reading or
/// attempt is this old (seconds), so repeated calls cannot storm a failing agent.
pub(crate) const USAGE_REFRESH_FLOOR: i64 = 60;

/// The models an agent offers as one of its profiles runs it.
pub(crate) type ProfileModelsFn = Rc<dyn Fn(Driver, &Profile) -> Vec<CatalogModel>>;

/// What `cross_agent_capabilities` reports about models and plan usage. The default knows no
/// model, no usage and no tag file (tests that do not exercise it).
#[derive(Clone)]
pub(crate) struct CatalogServices {
    /// The models a ready agent offers as `profile` runs it (its own model server's, or the
    /// vendor's); none for an agent that is not ready.
    pub models: ProfileModelsFn,
    /// The agent's plan usage as last read; `None` when the app keeps none.
    pub usage: Rc<dyn Fn(Driver) -> Option<Snapshot>>,
    /// The tag file, cached and re-read off the main thread only when it changed.
    pub tags: Rc<dyn Fn() -> LocalFuture<TagsState>>,
    /// Re-reads usage that is at least a minute old and waits up to the given time for it.
    pub refresh_usage: Rc<dyn Fn(std::time::Duration) -> LocalFuture<()>>,
    /// A Local server's usage as its headroom probe last read it, at the given time; `None`
    /// when the profile has no probe.
    pub local_usage: LocalUsageFn,
}

/// [`CatalogServices::local_usage`].
pub(crate) type LocalUsageFn =
    Rc<dyn Fn(&Profile, i64) -> Option<agent_core::delegation::wire::UsageInfo>>;

impl Default for CatalogServices {
    fn default() -> Self {
        Self {
            models: Rc::new(|_, _| Vec::new()),
            usage: Rc::new(|_| None),
            tags: Rc::new(|| -> LocalFuture<TagsState> {
                Box::pin(std::future::ready(TagsState {
                    tags: None,
                    status: Some("no model tag file configured".into()),
                }))
            }),
            refresh_usage: Rc::new(|_: std::time::Duration| -> LocalFuture<()> {
                Box::pin(std::future::ready(()))
            }),
            local_usage: Rc::new(|_, _| None),
        }
    }
}

/// `threads::cached_agent` plus `unset_list`, as a service.
pub(crate) type ResolveChild = dyn Fn(&Profile) -> Option<ResolvedChild>;
/// `threads::make_adapter`, as a service.
pub(crate) type MakeAdapter = dyn Fn(Driver, &str) -> Box<dyn Adapter>;

impl AppServices {
    /// A read on its own connection, after the writer's barrier (`threads::store_job`); `None`
    /// when it cannot be made within [`READ_FLUSH_WAIT`].
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Store) -> T + Send + 'static,
    ) -> Option<T> {
        self.read_within(READ_FLUSH_WAIT, job).await
    }

    /// [`Self::read`] given up after `limit`. Unlike a write, a read leaves nothing behind when
    /// given up, so a writer that never answers its barrier holds nobody for longer.
    pub(crate) async fn read_within<T: Send + 'static>(
        &self,
        limit: std::time::Duration,
        job: impl FnOnce(&Store) -> T + Send + 'static,
    ) -> Option<T> {
        let Some(path) = self.store_path.clone() else {
            return Some(job(self.handle.reader()));
        };
        let read = async {
            if let Some(writer) = self.handle.writer() {
                writer.barrier_receipt().await.ok()?;
            }
            gtk4::gio::spawn_blocking(move || {
                Store::with_pooled(&path, job)
                    .inspect_err(|e| {
                        tracing::warn!(
                            error = %agent_core::redact::redact(&e.to_string()),
                            "cannot open the thread store for a delegation read"
                        );
                    })
                    .ok()
            })
            .await
            .ok()
            .flatten()
        };
        gtk4::glib::future_with_timeout(limit, read)
            .await
            .ok()
            .flatten()
    }

    /// A durable control write (`StoreWriter::durable_call`). Any failure is
    /// `persistence_failed`, and the caller dispatches nothing. A slow commit is no failure: it
    /// is waited for, since the writer would still make it.
    pub(crate) async fn durable<T: Send + 'static>(
        &self,
        what: &'static str,
        job: impl FnOnce(&Store) -> agent_kit::store::Result<T> + Send + 'static,
    ) -> Result<T, ToolError> {
        let answer = if let Some(writer) = self.handle.writer() {
            writer
                .durable_receipt(what, job)
                .await
                .unwrap_or(Err(agent_kit::store::StoreError::WriterGone))
        } else {
            self.handle.reader().atomically(job)
        };
        answer.map_err(|e| {
            (self.report)(&format!("Cannot save delegation control state: {e}"));
            ToolError::new(
                ErrorCode::PersistenceFailed,
                "cannot commit delegation control state",
            )
        })
    }

    /// An ordinary write (`StoreWriter::write_sized`).
    pub(crate) fn write(
        &self,
        what: &'static str,
        thread: Option<&str>,
        force: bool,
        job: impl FnOnce(&Store) -> agent_kit::store::Result<()> + Send + 'static,
    ) {
        self.write_sized(what, thread, 4096, force, job);
    }
    pub(crate) fn write_sized(
        &self,
        what: &'static str,
        thread: Option<&str>,
        bytes: usize,
        force: bool,
        job: impl FnOnce(&Store) -> agent_kit::store::Result<()> + Send + 'static,
    ) {
        let answer = if let Some(writer) = self.handle.writer() {
            writer.write_sized(what, thread, bytes, force, job)
        } else {
            self.handle.reader().atomically(job)
        };
        if let Err(e) = answer {
            (self.report)(&format!("Cannot save delegation activity: {e}"));
        }
    }
}
