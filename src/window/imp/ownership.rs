use std::collections::HashSet;
use std::path::{Path, PathBuf};

use adw::prelude::*;
use adw::subclass::prelude::*;
use agent_core::change_owner::{Owner, Range, Span};
use agent_core::event::{ChangeRecord, FolderState};
use agent_kit::ownership::{self as owned, Floors, Judge, Shares, Visit};
use agent_kit::restore::{self, RestorePlan};
pub(super) use agent_kit::store::ownership::live_since;
use agent_kit::store::ownership::{Work, WorkAsk, WorkHistory, WorkRow};

use super::diffs::{now_ms, ThreadDiffs, WorktreeFrom};
use super::threads::{off_main, store_job};
use crate::diff::{DiffBase, FileStat};
use crate::git::{DiffOutcome, SessionStat, TabDiff};

/// What a page needs to say whose its changes are: its thread, when its session began, the agents in terminal pages and how its folder stood when its latest turn started.
#[derive(Debug, Clone, Default)]
pub(super) struct Attribution {
    pub thread: Option<String>,
    pub session_since: Option<i64>,
    pub visits: Vec<Visit>,
    pub states: Vec<FolderState>,
}

/// One diff's place and time, measured before its evidence is read.
struct Measured {
    toplevel: PathBuf,
    since: i64,
    until: i64,
    floors: Option<Floors>,
    from_turn: bool,
}

/// When another worktree's baseline and last turn were taken, and whether being alone in it makes its changes the thread's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SectionTimes {
    pub since: i64,
    pub turn: Option<(i64, i64)>,
    pub alone: bool,
}

impl SectionTimes {
    /// The times `diffs` recorded of `worktree`; one only edited in is not taken as the thread's where it was found late.
    pub fn of(diffs: &ThreadDiffs, toplevel: &Path) -> Self {
        let from = diffs.worktree_from(toplevel).unwrap_or(WorktreeFrom {
            since: now_ms(),
            late: true,
            made: false,
        });
        Self {
            since: from.since,
            turn: diffs.worktree_last_turn_times(toplevel),
            alone: from.made || !from.late,
        }
    }

    /// Whether the baseline is from before anything the thread did.
    fn since_creation(self) -> bool {
        self.since == i64::MIN
    }
}

/// Another worktree's files changed since its baseline.
pub(super) struct OtherChanges {
    pub toplevel: PathBuf,
    pub baseline: String,
    pub times: SectionTimes,
}

impl Attribution {
    /// What the store says was done from `since`, or from the thread's start when that is earlier and `from_creation` is set; `None` when it cannot be read.
    pub async fn history(&self, since: i64, from_creation: bool) -> Option<WorkHistory> {
        let ask = WorkAsk {
            thread: self.thread.clone(),
            since,
            from_creation,
            running_since: live_since(),
        };
        match store_job(move |s| s.work_history(&ask)).await? {
            Ok(history) => Some(history),
            Err(e) => {
                tracing::warn!("Could not read who changed the files: {e}");
                None
            }
        }
    }

    /// From when a page's own session counts.
    fn session(&self) -> i64 {
        self.session_since.unwrap_or_else(now_ms)
    }

    /// When the thread was made, or the page opened.
    fn started(&self, history: &WorkHistory) -> i64 {
        history.created_at.unwrap_or_else(|| self.session())
    }

    /// Measures the diff in `dir` for `base` from `from`, to checkpoint `to` when it has one; blocking.
    fn measure(
        &self,
        dir: &Path,
        base: DiffBase,
        from: &str,
        to: Option<&str>,
    ) -> Result<Measured, String> {
        let toplevel = crate::git::discover(dir)?
            .ok_or_else(|| "Not in a git repository".to_owned())?
            .toplevel;
        let mut measured = Measured {
            since: self.session(),
            until: i64::MAX,
            floors: None,
            from_turn: false,
            toplevel,
        };
        match base {
            DiffBase::ThisTab => {}
            DiffBase::LastTurn => {
                match owned::checkpoint_time(&measured.toplevel, from)? {
                    Some(since) => measured.since = since,
                    None => {
                        measured.since = 0;
                        measured.floors = Some(owned::floors(&measured.toplevel, from)?);
                    }
                }
                measured.from_turn = true;
                if let Some(to) = to {
                    measured.until = owned::checkpoint_time(&measured.toplevel, to)?
                        .ok_or("The turn's end has no known time")?
                        + 999;
                }
            }
            DiffBase::Uncommitted | DiffBase::TargetBranch => {
                measured.since = 0;
                measured.floors = Some(owned::floors(&measured.toplevel, from)?);
            }
        }
        Ok(measured)
    }

    /// The judge of a measured diff; blocking.
    fn judge_of(&self, measured: Measured, history: &WorkHistory) -> Judge {
        let settled = match owned::moved(&measured.toplevel, history, &self.states, measured.until)
        {
            Ok(settled) => settled,
            Err(e) => {
                tracing::warn!("Could not read what was checked out: {e}");
                return Judge::unknown();
            }
        };
        let evidence = owned::evidence(
            &measured.toplevel,
            history,
            &self.visits,
            live_since(),
            true,
        );
        let started = if measured.floors.is_some() {
            self.started(history)
        } else {
            measured.since
        };
        let mut range = Range {
            until: measured.until,
            settled,
            started,
            ..Range::from(measured.since)
        };
        if measured.from_turn && measured.floors.is_none() {
            range = range.from_turn_start(&evidence.own);
        }
        Judge {
            evidence: Some(evidence),
            range,
            floors: measured
                .floors
                .map(|f| f.seen(&measured.toplevel, history, &self.states)),
        }
    }

    /// Who may say whose each file of the diff in `dir` is, one with nothing to go by when that cannot be read.
    pub async fn judge(
        &self,
        dir: PathBuf,
        base: DiffBase,
        from: String,
        to: Option<String>,
    ) -> Judge {
        let me = self.clone();
        let measured = off_main("dating the changes", move || {
            me.measure(&dir, base, &from, to.as_deref())
        })
        .await;
        let measured = match measured {
            Ok(measured) => measured,
            Err(e) => {
                tracing::warn!("Could not date the changes: {e}");
                return Judge::unknown();
            }
        };
        let Some(history) = self.history(measured.since, false).await else {
            return Judge::unknown();
        };
        let me = self.clone();
        off_main("reading who changed the files", move || {
            Ok(me.judge_of(measured, &history))
        })
        .await
        .unwrap_or_else(|_| Judge::unknown())
    }

    /// `result` without the files only another thread changed, and whose the rest are.
    pub async fn divided(
        &self,
        dir: PathBuf,
        base: DiffBase,
        result: Result<DiffOutcome, String>,
    ) -> (Result<DiffOutcome, String>, Shares) {
        let diff = match result {
            Ok(DiffOutcome::Ready(diff)) if !diff.stats.is_empty() => diff,
            other => return (other, Shares::default()),
        };
        let judge = self
            .judge(dir, base, diff.from.clone(), diff.to_checkpoint.clone())
            .await;
        let (diff, shares) = owned::divide(diff, &judge);
        (Ok(DiffOutcome::Ready(diff)), shares)
    }

    /// The judge of another worktree's diff for `base`; blocking.
    fn section_judge(
        &self,
        history: &WorkHistory,
        toplevel: &Path,
        base: DiffBase,
        times: SectionTimes,
        from: &str,
    ) -> Judge {
        let evidence = owned::evidence(toplevel, history, &self.visits, live_since(), times.alone);
        let mut floors = None;
        let mut range = match base {
            DiffBase::ThisTab if times.since_creation() => Range::from(self.started(history)),
            DiffBase::ThisTab => Range::from(times.since),
            DiffBase::LastTurn => match times.turn {
                Some((since, until)) => Range {
                    until,
                    ..Range::from(since)
                }
                .from_turn_start(&evidence.own),
                None => return Judge::unknown(),
            },
            DiffBase::Uncommitted | DiffBase::TargetBranch => {
                match owned::floors(toplevel, from) {
                    Ok(found) => floors = Some(found.seen(toplevel, history, &[])),
                    Err(e) => {
                        tracing::warn!("Could not date the changes: {e}");
                        return Judge::unknown();
                    }
                }
                Range {
                    started: self.started(history),
                    ..Range::from(0)
                }
            }
        };
        match owned::moved(toplevel, history, &[], range.until) {
            Ok(settled) => range.settled = settled,
            Err(e) => {
                tracing::warn!("Could not read what was checked out: {e}");
                return Judge::unknown();
            }
        }
        Judge {
            evidence: Some(evidence),
            range,
            floors,
        }
    }

    /// Divides another worktree's diff for `base` by whose its files are; blocking.
    pub fn divide_section(
        &self,
        history: Option<&WorkHistory>,
        toplevel: &Path,
        base: DiffBase,
        times: SectionTimes,
        diff: TabDiff,
    ) -> (TabDiff, Shares) {
        let judge = history.map_or_else(Judge::unknown, |h| {
            self.section_judge(h, toplevel, base, times, &diff.from)
        });
        owned::divide(diff, &judge)
    }

    /// Reads what is needed to divide the other worktrees' diffs for `base`.
    pub async fn sections_history(
        &self,
        base: DiffBase,
        times: &[SectionTimes],
    ) -> Option<WorkHistory> {
        let since = match base {
            DiffBase::Uncommitted | DiffBase::TargetBranch => 0,
            DiffBase::LastTurn => earliest(times.iter().filter_map(|t| t.turn.map(|t| t.0))),
            DiffBase::ThisTab => earliest(
                times
                    .iter()
                    .filter(|t| !t.since_creation())
                    .map(|t| t.since),
            ),
        };
        let from_creation = times.iter().any(|t| t.since_creation());
        self.history(since, from_creation).await
    }

    /// `plan` leaving every file outside `scope` as it is, the undo point given up when who changed the files cannot be read.
    pub async fn leave_others(
        &self,
        repo: crate::git::RepoInfo,
        mut plan: RestorePlan,
        scope: UndoScope,
    ) -> Result<(crate::git::RepoInfo, RestorePlan), String> {
        if plan.is_empty() {
            return Ok((repo, plan));
        }
        let judge = match &scope {
            UndoScope::Own(base) => {
                let (top, target) = (repo.toplevel.clone(), plan.target.clone());
                Some(self.judge(top, *base, target, None).await)
            }
            UndoScope::Undone { .. } => None,
        };
        off_main("preparing the undo", move || {
            match (scope, judge) {
                (UndoScope::Undone { paths, state }, _) => {
                    let since = match restore::differing(&repo, &state, &plan.pinned.commit) {
                        Ok(since) => since,
                        Err(e) => {
                            restore::discard(&repo, &plan.pinned);
                            return Err(e);
                        }
                    };
                    plan.leave(&repo, |p| !paths.contains(p) || since.contains(p));
                }
                (UndoScope::Own(_), Some(judge)) if judge.evidence.is_some() => {
                    plan.leave(&repo, |p| judge.owner(&[p]) != Owner::Own);
                }
                (UndoScope::Own(_), _) => {
                    restore::discard(&repo, &plan.pinned);
                    return Err(
                        "Which files this thread changed could not be read, so nothing was undone."
                            .to_owned(),
                    );
                }
            }
            Ok((repo, plan))
        })
        .await
    }

    /// The files of `stats` a turn of the thread's own changed, as `record` kept it, and whether any other may be; blocking work off the main thread.
    pub async fn turn_files(
        &self,
        record: ChangeRecord,
        stats: Vec<FileStat>,
    ) -> (Vec<FileStat>, bool) {
        if stats.is_empty() {
            return (stats, false);
        }
        let Some(mut history) = self.history(record.since, false).await else {
            return (Vec::new(), true);
        };
        let me = self.clone();
        off_main("reading who changed the files", move || {
            let toplevel = PathBuf::from(&record.toplevel);
            let mut range = Range {
                until: record.until,
                ..Range::from(record.since)
            };
            if let Some(own) = history.own.first_mut() {
                own.rows.push(WorkRow {
                    at: record.until,
                    work: Work::Changes(record),
                });
            }
            range.settled = owned::moved(&toplevel, &history, &[], range.until)?;
            let evidence = owned::evidence(&toplevel, &history, &me.visits, live_since(), true);
            let judge = Judge {
                evidence: Some(evidence),
                range,
                floors: None,
            };
            Ok(judge.sort(stats))
        })
        .await
        .unwrap_or((Vec::new(), true))
    }

    /// Counts the thread's own changes in the page's folder and its other worktrees; `None` while that cannot be said.
    pub async fn count(
        &self,
        dir: String,
        key: u64,
        start: crate::diff::SessionStart,
        others: Vec<OtherChanges>,
    ) -> Result<Option<SessionStat>, String> {
        let has_others = !others.is_empty();
        let read = off_main("counting the session's changes", move || {
            let path = Path::new(&dir);
            let own = crate::git::session_changes(path, key, &start)?;
            if own.is_none() && !(has_others && matches!(crate::git::discover(path), Ok(None))) {
                return Ok(None);
            }
            let mut rest = Vec::new();
            for other in others.into_iter().filter(|o| o.toplevel.exists()) {
                match crate::git::worktree_changes(&other.toplevel, &other.baseline)? {
                    Some(stats) => rest.push((other, stats)),
                    None => return Ok(None),
                }
            }
            Ok(Some((own, rest)))
        })
        .await?;
        let Some((own, rest)) = read else {
            return Ok(None);
        };
        let nothing =
            own.as_ref().is_none_or(|o| o.stats.is_empty()) && rest.iter().all(|r| r.1.is_empty());
        if nothing {
            return Ok(Some(SessionStat::default()));
        }
        let since = earliest(
            std::iter::once(self.session()).chain(
                rest.iter()
                    .filter(|(o, _)| !o.times.since_creation())
                    .map(|(o, _)| o.times.since),
            ),
        );
        let from_creation = rest.iter().any(|(o, _)| o.times.since_creation());
        let Some(history) = self.history(since, from_creation).await else {
            return Ok(None);
        };
        let me = self.clone();
        off_main("counting the session's changes", move || {
            let mut total = SessionStat::default();
            let mut add = |judge: Judge, stats| {
                let stat = SessionStat::of(&judge.own(stats)?);
                total = SessionStat {
                    files: total.files + stat.files,
                    added: total.added + stat.added,
                    deleted: total.deleted + stat.deleted,
                };
                Some(())
            };
            if let Some(own) = own {
                let measured = Measured {
                    toplevel: own.toplevel,
                    since: me.session(),
                    until: i64::MAX,
                    floors: None,
                    from_turn: false,
                };
                if add(me.judge_of(measured, &history), own.stats).is_none() {
                    return Ok(None);
                }
            }
            for (other, stats) in rest {
                let judge = me.section_judge(
                    &history,
                    &other.toplevel,
                    DiffBase::ThisTab,
                    other.times,
                    &other.baseline,
                );
                if add(judge, stats).is_none() {
                    return Ok(None);
                }
            }
            Ok(Some(total))
        })
        .await
    }
}

/// Each worktree `diffs` has a baseline of, for its count.
pub(super) fn other_changes(diffs: &ThreadDiffs) -> Vec<OtherChanges> {
    diffs
        .known_worktrees()
        .into_iter()
        .filter_map(|toplevel| {
            Some(OtherChanges {
                baseline: diffs.worktree_start(&toplevel)?,
                times: SectionTimes::of(diffs, &toplevel),
                toplevel,
            })
        })
        .collect()
}

/// The earliest of `times`, or now when there is none.
fn earliest(times: impl Iterator<Item = i64>) -> i64 {
    times.min().unwrap_or_else(now_ms)
}

/// What an undo may put back.
#[derive(Debug, Clone)]
pub(super) enum UndoScope {
    Own(DiffBase),
    Undone {
        paths: HashSet<String>,
        state: String,
    },
}

impl super::AgentTerminalWindow {
    /// What says whose the changes of `page` are.
    pub(super) fn attribution(&self, page: &adw::TabPage) -> Attribution {
        let (thread, session_since, states) = self
            .with_page_tab(page, |t| match &t.chat {
                Some(chat) => (
                    Some(chat.thread.clone()),
                    chat.diffs.session_since(),
                    chat.diffs
                        .turn_mark()
                        .and_then(|turn| turn.folder())
                        .into_iter()
                        .collect(),
                ),
                None => (None, Some(epoch_ms(t.started_at)), Vec::new()),
            })
            .unwrap_or_default();
        Attribution {
            thread,
            session_since,
            visits: self.agent_visits(page),
            states,
        }
    }

    /// When and where an agent ran in each terminal page of any window but `except`.
    fn agent_visits(&self, except: &adw::TabPage) -> Vec<Visit> {
        let mine = self.obj().clone();
        let windows = self
            .obj()
            .application()
            .map(|app| app.windows())
            .unwrap_or_default();
        let all = std::iter::once(mine.clone()).chain(
            windows
                .into_iter()
                .filter_map(|w| w.downcast::<crate::window::AgentTerminalWindow>().ok())
                .filter(|w| *w != mine),
        );
        let mut visits = Vec::new();
        for window in all {
            let imp = window.imp();
            let config = imp.config.borrow();
            for tab in imp.tabs.borrow().iter() {
                let agent = tab.chat.is_none()
                    && tab.remote.is_none()
                    && &tab.page != except
                    && tab.profile.as_ref().is_some_and(|name| {
                        config
                            .profiles
                            .iter()
                            .any(|p| &p.name == name && crate::config::profile_driver(p).is_some())
                    });
                if !agent {
                    continue;
                }
                let quiet =
                    i64::try_from(tab.last_output.get().elapsed().as_millis()).unwrap_or(i64::MAX);
                let since = epoch_ms(tab.started_at);
                visits.push(Visit {
                    folder: PathBuf::from(&tab.dir),
                    span: Span {
                        since,
                        until: now_ms().saturating_sub(quiet).max(since),
                    },
                });
            }
        }
        visits
    }
}

/// `at` in milliseconds since the epoch.
fn epoch_ms(at: std::time::SystemTime) -> i64 {
    at.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}
