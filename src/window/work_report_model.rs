use std::collections::{HashMap, HashSet};
use std::path::Path;

use agent_core::redact::redact;
use agent_core::spend::format_tokens;
use agent_kit::store::{
    BranchWork, TaskRun, TaskTokens, WorkEntry, WorkQueue, WorkSince, WorkTask,
};
use agent_kit::worktree::worker_branch;
use gtk4::glib::{DateTime, TimeZone};

use super::agents_model::AgentState;
use super::merge_queue_model::project_label;

pub const SILENT_MS: i64 = 20 * 60 * 1000;
pub const DAYS: i32 = 8;
pub const DEFAULT_DAY: usize = 1;
pub const DEFAULT_HOUR: usize = 18;
const TEXT_CHARS: usize = 160;

/// A day the report can start on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Day {
    pub label: String,
    year: i32,
    month: i32,
    day: i32,
}

/// Returns the days the report can start on, today first.
pub fn days(now_ms: i64, zone: &TimeZone) -> Vec<Day> {
    let Some(now) = local(now_ms, zone) else {
        return Vec::new();
    };
    let noon = DateTime::new(
        zone,
        now.year(),
        now.month(),
        now.day_of_month(),
        12,
        0,
        0.0,
    );
    let Ok(noon) = noon else {
        return Vec::new();
    };
    (0..DAYS)
        .filter_map(|back| {
            let at = noon.add_days(-back).ok()?;
            let label = match back {
                0 => "Today".to_owned(),
                1 => "Yesterday".to_owned(),
                _ => at.format("%a %-d %b").ok()?.into(),
            };
            Some(Day {
                label,
                year: at.year(),
                month: at.month(),
                day: at.day_of_month(),
            })
        })
        .collect()
}

impl Day {
    /// Returns the time this day's clocks show `hour`, in epoch milliseconds.
    pub fn at(&self, hour: usize, zone: &TimeZone) -> Option<i64> {
        let hour = i32::try_from(hour).ok()?;
        let at = DateTime::new(zone, self.year, self.month, self.day, hour, 0, 0.0).ok()?;
        Some(at.to_unix() * 1000)
    }
}

fn local(at_ms: i64, zone: &TimeZone) -> Option<DateTime> {
    let utc = DateTime::from_unix_utc(at_ms.div_euclid(1000)).ok()?;
    utc.to_timezone(zone).ok()
}

/// The time the report is read at, and where.
pub struct Clock {
    pub now_ms: i64,
    pub zone: TimeZone,
}

impl Clock {
    /// Returns a time as "02:14", with its day when that is not today.
    pub fn time(&self, at_ms: i64) -> String {
        let (Some(at), Some(now)) = (local(at_ms, &self.zone), local(self.now_ms, &self.zone))
        else {
            return "an unknown time".to_owned();
        };
        let day = |t: &DateTime| (t.year(), t.month(), t.day_of_month());
        let yesterday = DateTime::new(
            &self.zone,
            now.year(),
            now.month(),
            now.day_of_month(),
            12,
            0,
            0.0,
        )
        .and_then(|noon| noon.add_days(-1));
        let format = if day(&at) == day(&now) {
            "%H:%M"
        } else if yesterday.is_ok_and(|y| day(&at) == day(&y)) {
            "yesterday %H:%M"
        } else {
            "%a %-d %b %H:%M"
        };
        at.format(format)
            .map_or_else(|_| "an unknown time".to_owned(), Into::into)
    }

    /// Returns how long ago a time was, as "25m" or "3h 05m".
    fn ago(&self, at_ms: i64) -> String {
        let minutes = (self.now_ms - at_ms).max(0) / 60_000;
        match (minutes / 60, minutes % 60) {
            (0, m) => format!("{m}m"),
            (h, m) => format!("{h}h {m:02}m"),
        }
    }

    fn silent_since(&self, at_ms: i64) -> bool {
        self.now_ms - at_ms >= SILENT_MS
    }
}

/// An agent that waits for the user's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub thread: String,
    pub worker: Option<String>,
    pub title: String,
}

/// What the app's windows and supervisor know of the agents running now.
#[derive(Debug, Clone, Default)]
pub struct Live {
    pub workers: HashMap<String, AgentState>,
    pub threads: HashMap<String, AgentState>,
    pub waiting: Vec<Waiting>,
}

/// Where a task of the report stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Standing {
    Asks,
    SetAside,
    Stalled,
    Failed,
    QueueStuck,
    NotQueued,
    NotStarted,
    Working,
    NothingToMerge,
    Merged,
}

impl Standing {
    /// Returns the words for this standing on a row.
    pub fn label(self) -> &'static str {
        match self {
            Standing::Asks => "Waiting for you",
            Standing::SetAside => "Set aside",
            Standing::Stalled => "Stalled",
            Standing::Failed => "Failed",
            Standing::QueueStuck => "Queue not running",
            Standing::NotQueued => "Not merged",
            Standing::NotStarted => "Not started",
            Standing::Working => "Working",
            Standing::NothingToMerge => "Nothing to merge",
            Standing::Merged => "Merged",
        }
    }

    /// Returns whether the work does not go on without the user.
    pub fn needs_user(self) -> bool {
        matches!(
            self,
            Standing::Asks
                | Standing::SetAside
                | Standing::Stalled
                | Standing::Failed
                | Standing::QueueStuck
        )
    }
}

/// What a row of the report opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    Thread {
        thread: String,
        worker: Option<String>,
    },
    MergeQueue,
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub title: String,
    pub standing: Standing,
    pub reason: String,
    pub place: Option<String>,
    pub tokens: Option<String>,
    pub link: Option<Link>,
}

impl Item {
    /// Returns the standing, the reason and the thread as one line.
    pub fn detail(&self) -> String {
        let said = format!("{}: {}", self.standing.label(), self.reason);
        match &self.place {
            Some(place) => format!("{said} · {place}"),
            None => said,
        }
    }

    /// Returns the whole line for a screen reader.
    pub fn spoken(&self) -> String {
        let said = format!("{}. {}", self.title, self.detail());
        match &self.tokens {
            Some(tokens) => format!("{said}. {tokens}"),
            None => said,
        }
    }
}

/// The items of one heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: &'static str,
    pub items: Vec<Item>,
}

impl Section {
    fn write(&self, out: &mut String) {
        out.push_str(&format!("\n{} ({})\n", self.title, self.items.len()));
        for item in &self.items {
            out.push_str(&format!("- {}: {}", item.title, item.detail()));
            if let Some(tokens) = &item.tokens {
                out.push_str(&format!(" · {tokens}"));
            }
            out.push('\n');
        }
    }
}

/// A collecting branch and how its tests went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collected {
    pub title: String,
    pub result: String,
}

/// What agents and merge queues did, in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub since: String,
    pub headline: String,
    pub tokens: String,
    pub sections: Vec<Section>,
    pub collected: Vec<Collected>,
}

impl Report {
    /// Returns whether nothing was done.
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// Returns the sections shown before the collecting branches and those after them.
    pub fn around_collected(&self) -> (&[Section], &[Section]) {
        let first = self.sections.first();
        let urgent = first.is_some_and(|section| section.title == NEEDS_YOU);
        self.sections.split_at(usize::from(urgent))
    }

    /// Returns the report as text to paste elsewhere.
    pub fn text(&self) -> String {
        let Self {
            since,
            headline,
            tokens,
            ..
        } = self;
        let mut out = format!("Work Report\n{since}\n{headline}\n{tokens}\n");
        let (before, after) = self.around_collected();
        before.iter().for_each(|section| section.write(&mut out));
        if !self.collected.is_empty() {
            out.push_str("\nCollecting Branches\n");
            for branch in &self.collected {
                out.push_str(&format!("- {}: {}\n", branch.title, branch.result));
            }
        }
        after.iter().for_each(|section| section.write(&mut out));
        out
    }
}

/// Returns text an agent or the user wrote as one short line without secrets.
fn line(text: &str) -> String {
    let clean = redact(text);
    let words: Vec<&str> = clean
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    let joined = words.join(" ");
    if joined.chars().count() <= TEXT_CHARS {
        return joined;
    }
    let cut: String = joined.chars().take(TEXT_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

fn or_untitled(title: &str) -> String {
    match line(title) {
        title if title.is_empty() => "Untitled thread".to_owned(),
        title => title,
    }
}

fn counted(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Says how many tokens a task used, or that its agent did not report them.
fn tokens_words(tokens: TaskTokens) -> String {
    match (tokens.reported_turns, tokens.silent_turns) {
        (0, _) => "Tokens unknown".to_owned(),
        (_, 0) => format!("{} tokens", format_tokens(tokens.known)),
        _ => format!("At least {} tokens", format_tokens(tokens.known)),
    }
}

fn total_words(items: &[TaskTokens], outside: usize) -> String {
    if items.is_empty() && outside == 0 {
        return "Tokens used by these tasks: none".to_owned();
    }
    let unknown = outside + items.iter().filter(|t| t.reported_turns == 0).count();
    let partly = items
        .iter()
        .any(|t| t.reported_turns > 0 && t.silent_turns > 0);
    let known = items
        .iter()
        .fold(0u64, |sum, t| sum.saturating_add(t.known));
    if unknown == items.len() + outside {
        return "Tokens used by these tasks: unknown".to_owned();
    }
    let least = if partly { "at least " } else { "" };
    let rest = match unknown {
        0 => String::new(),
        n => format!(", unknown for {}", counted(n, "task", "tasks")),
    };
    let known = format_tokens(known);
    format!("Tokens used by these tasks: {least}{known}{rest}")
}

/// Says where a branch stands in a merge queue.
fn entry_standing(queue: &WorkQueue, entry: &WorkEntry, clock: &Clock) -> (Standing, String) {
    let into = line(&queue.collecting);
    let aside = |why: &str| (Standing::SetAside, why.to_owned());
    match entry.state.as_str() {
        "merged" | "already_merged" => {
            let merged = match entry.merged_at {
                Some(at) => format!("into {into} at {}", clock.time(at)),
                None => format!("{into} had it already"),
            };
            match &entry.tip_now {
                Some(now) if *now != entry.branch_tip => (
                    Standing::NotQueued,
                    "the branch has changed since it was merged; add it to the queue again".into(),
                ),
                _ => (Standing::Merged, merged),
            }
        }
        "queued" | "testing" | "passed" if queue.stopped => (
            Standing::NotStarted,
            format!("the merge queue for {into} is stopped"),
        ),
        "queued" => (
            Standing::NotStarted,
            format!("it waits in the merge queue for {into}"),
        ),
        "testing" | "passed" => (
            Standing::Working,
            format!("its merge into {into} is being tested"),
        ),
        "conflict" => aside(&format!("it conflicts with {into}")),
        "tests_failed" => match entry.exit_code {
            Some(code) => aside(&format!("the tests failed (exit code {code})")),
            None => aside("the tests were killed"),
        },
        "timed_out" => aside("the tests ran past the time limit"),
        "unmergeable" => aside("it cannot be merged"),
        other => {
            let words = line(&other.replace('_', " "));
            match entry.finished_at {
                Some(_) => aside(&words),
                None => (
                    Standing::NotStarted,
                    format!("in the merge queue for {into}: {words}"),
                ),
            }
        }
    }
}

/// Says where a task's agent stands while that matters more than its branch, if it does.
fn agent_standing(task: &WorkTask, heard_at: i64, clock: &Clock) -> Option<(Standing, String)> {
    let heard = || format!("{} ({} ago)", clock.time(heard_at), clock.ago(heard_at));
    let why = || {
        let said = task.reason.as_deref().map(line).filter(|s| !s.is_empty());
        said.unwrap_or_else(|| "it gave no reason".to_owned())
    };
    match task.run {
        _ if task.asks => Some((
            Standing::Asks,
            format!("it asked at {}", clock.time(task.last_at)),
        )),
        TaskRun::Active if clock.silent_since(heard_at) => {
            let what = if task.started {
                "no activity"
            } else {
                "it never began, and no activity"
            };
            Some((Standing::Stalled, format!("{what} since {}", heard())))
        }
        TaskRun::Active if !task.started => {
            Some((Standing::NotStarted, "its agent is starting".to_owned()))
        }
        TaskRun::Active => Some((
            Standing::Working,
            format!("last active at {}", clock.time(heard_at)),
        )),
        TaskRun::Lost => Some((
            Standing::Stalled,
            format!(
                "it was cut off when the app closed; last active at {}",
                heard()
            ),
        )),
        TaskRun::Failed if !task.started => Some((Standing::NotStarted, why())),
        TaskRun::Failed => Some((
            Standing::Failed,
            format!("{}, at {}", why(), clock.time(task.last_at)),
        )),
        TaskRun::Never => Some((Standing::NotStarted, "its agent was not started".to_owned())),
        TaskRun::Completed | TaskRun::Interrupted => None,
    }
}

const LEFT_BRANCH: &str = "; its folder left its own branch, so look there for more work";

/// Says what became of a finished agent's work that is in no merge queue.
fn unqueued_standing(task: &WorkTask) -> (Standing, String) {
    let ended = if task.run == TaskRun::Interrupted {
        "stopped before it finished"
    } else {
        "finished"
    };
    let branch = task.branch.as_ref();
    let elsewhere = branch.is_some_and(|branch| branch.elsewhere);
    let (standing, rest) = match branch.map(|branch| branch.work) {
        None => (Standing::NothingToMerge, "without a branch of its own"),
        Some(BranchWork::Empty | BranchWork::Gone) if elsewhere => (
            Standing::NotQueued,
            "but its folder left its own branch; look there for its work",
        ),
        Some(BranchWork::Empty) => (Standing::NothingToMerge, "without a change"),
        Some(BranchWork::Gone) => (Standing::NothingToMerge, "and its branch is gone"),
        Some(BranchWork::Uncommitted) => (Standing::NotQueued, "with changes it did not commit"),
        Some(BranchWork::Committed) => (Standing::NotQueued, "but not added to a merge queue"),
        Some(BranchWork::Unbased) => (
            Standing::NotQueued,
            "but not added to a merge queue; where its branch began is unknown",
        ),
        Some(BranchWork::Unread) => (
            Standing::NotQueued,
            "but not added to a merge queue; its branch could not be read",
        ),
    };
    let said = branch.is_some_and(|b| matches!(b.work, BranchWork::Empty | BranchWork::Gone));
    let more = if elsewhere && !said { LEFT_BRANCH } else { "" };
    (standing, format!("{ended} {rest}{more}"))
}

/// Returns a task with what the app knows of its agent now.
fn as_it_is_now(mut task: WorkTask, live: &Live) -> (WorkTask, bool) {
    let state = match &task.worker {
        Some(worker) => live.workers.get(worker),
        None => live.threads.get(&task.thread),
    };
    let state = state.copied();
    match state {
        Some(AgentState::Waiting) => task.asks = true,
        Some(AgentState::Running | AgentState::Starting | AgentState::Stopping) => {
            task.run = TaskRun::Active;
            task.asks = false;
            task.started |= state != Some(AgentState::Starting);
        }
        Some(AgentState::Background) => {
            task.run = TaskRun::Active;
            task.started = true;
        }
        Some(AgentState::Idle) | None => {
            if task.worker.is_none() && task.run == TaskRun::Active {
                task.run = TaskRun::Lost;
            }
        }
    }
    (task, state == Some(AgentState::Background))
}

/// Returns the sub-agents under a task, however deep.
fn sub_agents<'a>(task: &WorkTask, tasks: &'a [WorkTask]) -> Vec<&'a WorkTask> {
    let workers = tasks.iter().filter(|t| t.worker.is_some());
    let Some(worker) = task.worker.as_deref() else {
        return workers.filter(|t| t.thread == task.thread).collect();
    };
    let workers: Vec<&WorkTask> = workers.collect();
    let mut seen = HashSet::from([worker]);
    let mut found = Vec::new();
    loop {
        let next = workers.iter().find(|t| {
            let under = t.parent.as_deref().is_some_and(|p| seen.contains(p));
            under && t.worker.as_deref().is_some_and(|w| !seen.contains(w))
        });
        let Some(next) = next else {
            return found;
        };
        seen.extend(next.worker.as_deref());
        found.push(*next);
    }
}

/// Says where a task's agent stands, with the sub-agents it may be waiting for.
fn standing_with_sub_agents(
    task: &WorkTask,
    tasks: &[WorkTask],
    clock: &Clock,
) -> Option<(Standing, String)> {
    let under = sub_agents(task, tasks);
    if task.run == TaskRun::Active && !task.asks && under.iter().any(|t| t.asks) {
        let reason = "it waits for a sub-agent that asked you something";
        return Some((Standing::Working, reason.to_owned()));
    }
    let running = under.iter().filter(|t| t.run == TaskRun::Active);
    let heard_at = running.map(|t| t.last_at).fold(task.last_at, i64::max);
    agent_standing(task, heard_at, clock)
}

/// Says where a task's branch stands in a queue, which its folder may have left behind since.
fn queued_standing(
    task: &WorkTask,
    queue: &WorkQueue,
    entry: &WorkEntry,
    clock: &Clock,
) -> (Standing, String) {
    let (standing, reason) = entry_standing(queue, entry, clock);
    let elsewhere = task.branch.as_ref().is_some_and(|branch| branch.elsewhere);
    let more = if elsewhere { LEFT_BRANCH } else { "" };
    let (standing, reason) = match task.branch.as_ref().map(|branch| branch.work) {
        Some(BranchWork::Uncommitted) if standing == Standing::Merged => (
            Standing::NotQueued,
            "its commits were merged, but its folder has changes it did not commit".to_owned(),
        ),
        work if standing == Standing::Merged => {
            let unread = if work == Some(BranchWork::Unread) {
                "; its folder could not be checked for later changes"
            } else {
                ""
            };
            if elsewhere {
                let merged = format!("its branch was merged ({reason}){unread}");
                (Standing::NotQueued, merged)
            } else {
                (standing, format!("{reason}{unread}"))
            }
        }
        _ => (standing, reason),
    };
    (standing, format!("{reason}{more}"))
}

fn task_items(
    task: &WorkTask,
    in_background: bool,
    tasks: &[WorkTask],
    queues: &[WorkQueue],
    clock: &Clock,
) -> Vec<Item> {
    let archived = if task.archived { " (archived)" } else { "" };
    let title = match (&task.worker, line(&task.name)) {
        (None, _) => format!("{}{archived}", or_untitled(&task.name)),
        (Some(_), name) if name.is_empty() => "Unnamed sub-agent".to_owned(),
        (Some(_), name) => name,
    };
    let item = |(standing, reason): (Standing, String)| Item {
        title: title.clone(),
        standing,
        reason,
        place: task
            .worker
            .as_ref()
            .map(|_| format!("in {}{archived}", or_untitled(&task.thread_title))),
        tokens: Some(tokens_words(task.tokens)),
        link: Some(Link::Thread {
            thread: task.thread.clone(),
            worker: task.worker.clone(),
        }),
    };
    let entries: Vec<(&WorkQueue, &WorkEntry)> = queues
        .iter()
        .flat_map(|queue| queue.entries.iter().map(move |entry| (queue, entry)))
        .filter(|(queue, entry)| task.queued_as(queue, entry))
        .collect();
    let agent = if in_background && !task.asks {
        Some((Standing::Working, "its background work goes on".to_owned()))
    } else {
        standing_with_sub_agents(task, tasks, clock)
    };
    let newest = entries.iter().map(|(_, entry)| entry.queued_at).max();
    let goes_on = task.asks || task.run == TaskRun::Active;
    match agent {
        Some(agent) if goes_on || newest.is_none_or(|at| at < task.began_at) => vec![item(agent)],
        _ if entries.is_empty() => vec![item(unqueued_standing(task))],
        _ => entries
            .into_iter()
            .map(|(queue, entry)| item(queued_standing(task, queue, entry, clock)))
            .collect(),
    }
}

/// Returns a line for a branch whose thread is not known.
fn stray_item(queue: &WorkQueue, entry: &WorkEntry, clock: &Clock) -> Item {
    let (standing, reason) = entry_standing(queue, entry, clock);
    let of_a_worker = entry.branch.starts_with(&worker_branch(""));
    Item {
        title: line(&entry.branch),
        standing,
        reason,
        place: Some(if of_a_worker {
            "its thread was deleted".to_owned()
        } else {
            "no thread is known for it".to_owned()
        }),
        tokens: Some(tokens_words(TaskTokens::default())),
        link: None,
    }
}

fn is_waiting(entry: &WorkEntry) -> bool {
    entry.finished_at.is_none()
}

/// Says why a queue with branches left does not go on, if it does not.
fn stuck_item(queue: &WorkQueue, name: &str, clock: &Clock) -> Option<Item> {
    let waiting = queue.entries.iter().filter(|e| is_waiting(e)).count();
    if waiting == 0 {
        return None;
    }
    let left = counted(waiting, "branch waits", "branches wait");
    let moved_at = queue
        .entries
        .iter()
        .flat_map(|e| {
            [
                Some(e.queued_at),
                e.tests_started_at,
                e.tests_ended_at,
                e.finished_at,
            ]
        })
        .flatten()
        .max()?;
    let tests_ms = i64::try_from(queue.timeout_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000);
    let testing = queue.entries.iter().any(|e| e.state == "testing");
    let patience = if testing { tests_ms } else { 0 };
    let reason = if queue.stopped {
        format!("it is stopped, and {left}")
    } else if clock.silent_since(moved_at.saturating_add(patience)) {
        format!(
            "{left}, and nothing has moved since {}; open it to see why",
            clock.time(moved_at)
        )
    } else {
        return None;
    };
    Some(Item {
        title: name.to_owned(),
        standing: Standing::QueueStuck,
        reason,
        place: None,
        tokens: None,
        link: Some(Link::MergeQueue),
    })
}

/// Says how the tests of a collecting branch went.
fn test_result(queue: &WorkQueue, clock: &Clock) -> String {
    let recent = queue.entries.iter().filter(|e| e.recent);
    let (mut merged, mut aside, mut left) = (0, 0, 0);
    for entry in recent {
        match entry.state.as_str() {
            "merged" | "already_merged" => merged += 1,
            _ if is_waiting(entry) => left += 1,
            _ => aside += 1,
        }
    }
    let tests = match (&queue.last_merge, &queue.collecting_now) {
        (None, _) => "Tests unknown: the queue has merged nothing into it".to_owned(),
        (Some((at, commit)), Some(now)) if commit != now => format!(
            "Tests unknown: the branch has changed since they passed at {}",
            clock.time(*at)
        ),
        (Some((at, _)), Some(_)) => format!("Tests passed at {}", clock.time(*at)),
        (Some((at, _)), None) => format!(
            "Tests passed at {}, but the branch could not be read now",
            clock.time(*at)
        ),
    };
    format!("{tests} · {merged} merged, {aside} set aside, {left} waiting")
}

const NEEDS_YOU: &str = "Needs You";

const SECTIONS: [(&str, &[Standing]); 6] = [
    (
        NEEDS_YOU,
        &[
            Standing::Asks,
            Standing::QueueStuck,
            Standing::SetAside,
            Standing::Stalled,
            Standing::Failed,
        ],
    ),
    ("Finished, Not Merged", &[Standing::NotQueued]),
    ("Not Started", &[Standing::NotStarted]),
    ("Still Working", &[Standing::Working]),
    ("Merged", &[Standing::Merged]),
    ("Nothing to Merge", &[Standing::NothingToMerge]),
];

fn headline(items: &[Item], since: &str) -> String {
    if items.is_empty() {
        return format!(
            "No sub-agent or worktree thread worked, and no branch was queued, since {since}."
        );
    }
    let count = |wanted: fn(Standing) -> bool| items.iter().filter(|i| wanted(i.standing)).count();
    let mut parts = vec![match count(Standing::needs_user) {
        0 => "Nothing needs you".to_owned(),
        n => counted(n, "needs you", "need you"),
    }];
    let rest: [(usize, &str); 5] = [
        (count(|s| s == Standing::Merged), "merged"),
        (count(|s| s == Standing::SetAside), "set aside"),
        (count(|s| s == Standing::NotStarted), "not started"),
        (
            count(|s| s == Standing::NotQueued),
            "finished but not merged",
        ),
        (count(|s| s == Standing::Working), "still working"),
    ];
    parts.extend(
        rest.iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}")),
    );
    parts.join(" · ")
}

/// Puts what the store, git and the app know of the work since `since_ms` in words.
pub fn report(work: WorkSince, live: &Live, since_ms: i64, clock: &Clock) -> Report {
    let WorkSince { tasks, queues } = work;
    let (tasks, background): (Vec<WorkTask>, Vec<bool>) = tasks
        .into_iter()
        .map(|task| as_it_is_now(task, live))
        .unzip();
    let name = |queue: &WorkQueue| {
        let repos = queues.iter().map(|q| q.repo.as_path());
        let project = line(&project_label(Path::new(&queue.repo), repos));
        format!("{project} → {}", line(&queue.collecting))
    };
    let mut items: Vec<Item> = queues
        .iter()
        .filter_map(|queue| stuck_item(queue, &name(queue), clock))
        .collect();
    let listed = |waiting: &Waiting| {
        tasks
            .iter()
            .any(|task| task.thread == waiting.thread && task.worker == waiting.worker)
    };
    for waiting in live.waiting.iter().filter(|waiting| !listed(waiting)) {
        items.push(Item {
            title: or_untitled(&waiting.title),
            standing: Standing::Asks,
            reason: "it asked you something".to_owned(),
            place: None,
            tokens: None,
            link: Some(Link::Thread {
                thread: waiting.thread.clone(),
                worker: waiting.worker.clone(),
            }),
        });
    }
    for (task, in_background) in tasks.iter().zip(background) {
        items.extend(task_items(task, in_background, &tasks, &queues, clock));
    }
    let mut strays = 0;
    for queue in &queues {
        for entry in queue.entries.iter().filter(|entry| entry.recent) {
            if !tasks.iter().any(|task| task.queued_as(queue, entry)) {
                strays += 1;
                items.push(stray_item(queue, entry, clock));
            }
        }
    }
    let since = clock.time(since_ms);
    let counts: Vec<TaskTokens> = tasks.iter().map(|task| task.tokens).collect();
    Report {
        headline: headline(&items, &since),
        since: format!("Since {since}, as of {}", clock.time(clock.now_ms)),
        tokens: total_words(&counts, strays),
        collected: queues
            .iter()
            .filter(|queue| queue.entries.iter().any(|entry| entry.recent))
            .map(|queue| Collected {
                title: name(queue),
                result: test_result(queue, clock),
            })
            .collect(),
        sections: SECTIONS
            .iter()
            .filter_map(|(title, standings)| {
                let of = |standing: &Standing| {
                    let standing = *standing;
                    items
                        .iter()
                        .filter(move |i| i.standing == standing)
                        .cloned()
                };
                let items: Vec<Item> = standings.iter().flat_map(of).collect();
                (!items.is_empty()).then_some(Section { title, items })
            })
            .collect(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use agent_kit::store::{MergeState, TaskBranch};

    use super::super::merge_queue_model::{entry_words, tests::entry as merge_entry, Activity};
    use super::*;

    const ALL: [Standing; 10] = [
        Standing::Asks,
        Standing::SetAside,
        Standing::Stalled,
        Standing::Failed,
        Standing::QueueStuck,
        Standing::NotQueued,
        Standing::NotStarted,
        Standing::Working,
        Standing::NothingToMerge,
        Standing::Merged,
    ];

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;

    fn zone() -> TimeZone {
        TimeZone::new(Some("America/Toronto"))
    }

    fn at(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> i64 {
        let at = DateTime::new(&zone(), year, month, day, hour, minute, 0.0).expect("time");
        at.to_unix() * 1000
    }

    /// Seven in the morning of 12 January 2027 in Toronto.
    fn morning() -> Clock {
        Clock {
            now_ms: at(2027, 1, 12, 7, 0),
            zone: zone(),
        }
    }

    fn tokens(known: u64) -> TaskTokens {
        TaskTokens {
            known,
            reported_turns: 1,
            silent_turns: 0,
        }
    }

    /// A worker that finished with commits at two in the morning.
    pub(crate) fn worker(id: &str) -> WorkTask {
        WorkTask {
            thread: "lead".into(),
            thread_title: "Sprint".into(),
            archived: false,
            worker: Some(id.into()),
            parent: Some("w_root".into()),
            events_in: format!("backing-{id}"),
            name: format!("Task {id}"),
            started: true,
            asks: false,
            run: TaskRun::Completed,
            reason: None,
            began_at: at(2027, 1, 12, 1, 0),
            last_at: at(2027, 1, 12, 2, 0),
            tokens: tokens(1_500),
            branch: Some(TaskBranch {
                name: worker_branch(id),
                repo: "/r/app".into(),
                worktree: PathBuf::from("/wt").join(id),
                base: Some("abc".into()),
                work: BranchWork::Committed,
                elsewhere: false,
            }),
            recent: true,
        }
    }

    pub(crate) fn entry(branch: &str, state: &str) -> WorkEntry {
        let done = !matches!(state, "queued" | "testing" | "passed");
        let finished_at = done.then(|| at(2027, 1, 12, 3, 10));
        WorkEntry {
            id: 1,
            branch: branch.into(),
            branch_tip: "tip".into(),
            tip_now: Some("tip".into()),
            state: state.into(),
            exit_code: None,
            queued_at: at(2027, 1, 12, 2, 30),
            tests_started_at: None,
            tests_ended_at: None,
            finished_at,
            merged_at: finished_at.filter(|_| state == "merged"),
            recent: true,
        }
    }

    pub(crate) fn queue(entries: Vec<WorkEntry>) -> WorkQueue {
        WorkQueue {
            id: "q".into(),
            repo: "/r/app".into(),
            collecting: "sprint".into(),
            collecting_now: Some("top".into()),
            stopped: false,
            timeout_secs: 3600,
            last_merge: Some((at(2027, 1, 12, 3, 10), "top".into())),
            entries,
        }
    }

    fn told(tasks: Vec<WorkTask>, queues: Vec<WorkQueue>, live: &Live) -> Report {
        let since = at(2027, 1, 11, 18, 0);
        report(WorkSince { tasks, queues }, live, since, &morning())
    }

    fn only(tasks: Vec<WorkTask>, queues: Vec<WorkQueue>) -> Item {
        let report = told(tasks, queues, &Live::default());
        let mut items: Vec<Item> = report.sections.into_iter().flat_map(|s| s.items).collect();
        assert_eq!(items.len(), 1, "{items:?}");
        items.remove(0)
    }

    #[test]
    fn every_standing_has_a_place_in_exactly_one_section() {
        for standing in ALL {
            match standing {
                Standing::Asks
                | Standing::SetAside
                | Standing::Stalled
                | Standing::Failed
                | Standing::QueueStuck
                | Standing::NotQueued
                | Standing::NotStarted
                | Standing::Working
                | Standing::NothingToMerge
                | Standing::Merged => {}
            }
            let holding: Vec<&str> = SECTIONS
                .iter()
                .filter(|(_, standings)| standings.contains(&standing))
                .map(|(title, _)| *title)
                .collect();
            assert_eq!(holding.len(), 1, "{standing:?}");
            assert_eq!(holding[0] == "Needs You", standing.needs_user());
            assert!(!standing.label().is_empty());
        }
    }

    #[test]
    fn each_task_is_merged_set_aside_or_not_started_with_a_reason_and_its_thread() {
        let states = ["merged", "tests_failed", "queued"];
        let tasks = ["w_a", "w_b", "w_c"].map(worker);
        let entries = ["w_a", "w_b", "w_c"]
            .into_iter()
            .zip(states)
            .map(|(id, state)| entry(&worker_branch(id), state))
            .collect();
        let report = told(tasks.into(), vec![queue(entries)], &Live::default());
        let said: Vec<(&str, String)> = report
            .sections
            .iter()
            .flat_map(|s| s.items.iter().map(|i| (i.title.as_str(), i.detail())))
            .collect();
        assert_eq!(
            said,
            [
                (
                    "app → sprint",
                    "Queue not running: 1 branch waits, and nothing has moved since 03:10; open \
                     it to see why"
                        .to_owned()
                ),
                (
                    "Task w_b",
                    "Set aside: the tests were killed · in Sprint".to_owned()
                ),
                (
                    "Task w_c",
                    "Not started: it waits in the merge queue for sprint · in Sprint".to_owned()
                ),
                (
                    "Task w_a",
                    "Merged: into sprint at 03:10 · in Sprint".to_owned()
                ),
            ]
        );
        let links = report.sections[1..].iter().flat_map(|s| &s.items);
        for link in links.map(|i| i.link.clone()) {
            assert!(matches!(link, Some(Link::Thread { thread, .. }) if thread == "lead"));
        }
        assert_eq!(
            report.headline,
            "2 need you · 1 merged · 1 set aside · 1 not started"
        );
        assert_eq!(
            report.collected[0].result,
            "Tests passed at 03:10 · 1 merged, 1 set aside, 1 waiting"
        );
        assert_eq!(report.tokens, "Tokens used by these tasks: 4.5k");
    }

    #[test]
    fn set_aside_reasons_say_what_the_queue_list_says() {
        for state in [
            MergeState::TestsFailed,
            MergeState::TimedOut,
            MergeState::Unmergeable,
        ] {
            let (standing, reason) =
                entry_standing(&queue(vec![]), &entry("b", state.as_str()), &morning());
            let said = format!("{}: {reason}", standing.label());
            assert_eq!(said, entry_words(&merge_entry(1, state), &Activity::Idle));
        }
        for state in MergeState::ALL {
            let mut entry = entry("b", state.as_str());
            entry.finished_at = state.is_final().then_some(1);
            let (standing, reason) = entry_standing(&queue(vec![]), &entry, &morning());
            assert!(!reason.is_empty());
            let over = matches!(standing, Standing::Merged | Standing::SetAside);
            assert_eq!(over, state.is_final(), "{state:?}");
        }
    }

    #[test]
    fn a_state_this_build_does_not_know_still_says_something() {
        let waiting = WorkEntry {
            finished_at: None,
            ..entry("b", "being_resolved")
        };
        let (standing, reason) = entry_standing(&queue(vec![]), &waiting, &morning());
        assert_eq!(standing, Standing::NotStarted);
        assert_eq!(reason, "in the merge queue for sprint: being resolved");
        let (standing, reason) = entry_standing(&queue(vec![]), &entry("b", "gave_up"), &morning());
        assert_eq!((standing, reason.as_str()), (Standing::SetAside, "gave up"));
    }

    #[test]
    fn a_worker_silent_for_twenty_minutes_is_stalled_with_the_time_it_stopped() {
        let running = |minutes: i64| WorkTask {
            run: TaskRun::Active,
            last_at: morning().now_ms - minutes * MIN,
            ..worker("w_a")
        };
        let item = only(vec![running(20)], vec![]);
        assert_eq!(item.standing, Standing::Stalled);
        assert_eq!(item.reason, "no activity since 06:40 (20m ago)");
        let item = only(vec![running(19)], vec![]);
        assert_eq!(item.detail(), "Working: last active at 06:41 · in Sprint");
        let item = only(vec![running(-5)], vec![]);
        assert_eq!(item.standing, Standing::Working, "the clock went back");
        let silent = WorkTask {
            started: false,
            ..running(600)
        };
        let item = only(vec![silent], vec![]);
        assert_eq!(
            item.reason,
            "it never began, and no activity since yesterday 21:00 (10h 00m ago)"
        );
    }

    #[test]
    fn a_worker_waiting_for_its_own_sub_agent_is_not_stalled() {
        let parent = WorkTask {
            run: TaskRun::Active,
            last_at: morning().now_ms - 5 * HOUR,
            ..worker("w_a")
        };
        let child = WorkTask {
            parent: Some("w_a".into()),
            run: TaskRun::Active,
            last_at: morning().now_ms - MIN,
            ..worker("w_b")
        };
        let tree = vec![parent.clone(), child.clone()];
        let report = told(tree, vec![], &Live::default());
        assert_eq!(report.headline, "Nothing needs you · 2 still working");
        let ended = WorkTask {
            run: TaskRun::Completed,
            ..child
        };
        let report = told(vec![parent, ended], vec![], &Live::default());
        assert_eq!(report.sections[0].items[0].standing, Standing::Stalled);
    }

    #[test]
    fn a_parent_is_not_stalled_while_a_sub_agent_below_it_waits_for_the_user() {
        let silent = |id: &str, parent: &str| WorkTask {
            parent: Some(parent.into()),
            run: TaskRun::Active,
            last_at: morning().now_ms - 5 * HOUR,
            ..worker(id)
        };
        let lead = WorkTask {
            worker: None,
            name: "Lead".into(),
            ..silent("w_x", "")
        };
        let tree = vec![
            lead,
            silent("w_a", "w_root"),
            silent("w_b", "w_a"),
            silent("w_c", "w_b"),
        ];
        let live = Live {
            workers: HashMap::from([("w_c".to_owned(), AgentState::Waiting)]),
            threads: HashMap::from([("lead".to_owned(), AgentState::Running)]),
            waiting: Vec::new(),
        };
        let report = told(tree.clone(), vec![], &live);
        assert_eq!(report.headline, "1 needs you · 3 still working");
        assert_eq!(report.sections[0].items[0].title, "Task w_c");
        for item in &report.sections[1].items {
            assert_eq!(
                item.reason,
                "it waits for a sub-agent that asked you something"
            );
        }
        let answered = Live {
            workers: HashMap::new(),
            ..live
        };
        let report = told(tree, vec![], &answered);
        assert_eq!(report.headline, "4 need you");
    }

    #[test]
    fn an_agent_cut_off_failed_or_never_started_says_so() {
        let lost = WorkTask {
            run: TaskRun::Lost,
            reason: Some("restart".into()),
            ..worker("w_a")
        };
        let item = only(vec![lost], vec![]);
        assert_eq!(item.standing, Standing::Stalled);
        assert!(item.reason.ends_with("last active at 02:00 (5h 00m ago)"));
        let failed = WorkTask {
            run: TaskRun::Failed,
            reason: Some("no quota\nleft".into()),
            ..worker("w_a")
        };
        let item = only(vec![failed.clone()], vec![]);
        assert_eq!(item.detail(), "Failed: no quota left, at 02:00 · in Sprint");
        let unstarted = WorkTask {
            started: false,
            ..failed
        };
        let item = only(vec![unstarted], vec![]);
        assert_eq!(item.standing, Standing::NotStarted);
        let never = WorkTask {
            run: TaskRun::Never,
            ..worker("w_a")
        };
        assert_eq!(only(vec![never], vec![]).standing, Standing::NotStarted);
    }

    #[test]
    fn a_finished_worker_in_no_queue_says_whether_there_is_something_to_merge() {
        let of = |work: Option<BranchWork>| {
            let mut task = worker("w_a");
            task.branch = task
                .branch
                .zip(work)
                .map(|(b, work)| TaskBranch { work, ..b });
            only(vec![task], vec![])
        };
        for (work, standing) in [
            (None, Standing::NothingToMerge),
            (Some(BranchWork::Empty), Standing::NothingToMerge),
            (Some(BranchWork::Gone), Standing::NothingToMerge),
            (Some(BranchWork::Unbased), Standing::NotQueued),
            (Some(BranchWork::Committed), Standing::NotQueued),
            (Some(BranchWork::Uncommitted), Standing::NotQueued),
            (Some(BranchWork::Unread), Standing::NotQueued),
        ] {
            assert_eq!(of(work).standing, standing, "{work:?}");
        }
    }

    #[test]
    fn what_waits_for_the_user_comes_first_from_the_store_or_the_open_windows() {
        let asks = WorkTask {
            run: TaskRun::Active,
            ..worker("w_a")
        };
        let live = Live {
            workers: HashMap::from([("w_a".to_owned(), AgentState::Waiting)]),
            threads: HashMap::new(),
            waiting: [("lead", Some("w_a")), ("t", None)]
                .map(|(thread, worker)| Waiting {
                    thread: thread.into(),
                    worker: worker.map(str::to_owned),
                    title: "Plain thread".into(),
                })
                .into(),
        };
        let aside = queue(vec![entry("by-hand", "conflict")]);
        let report = told(vec![asks], vec![aside], &live);
        let first = &report.sections[0];
        assert_eq!(first.title, "Needs You");
        let titles: Vec<&str> = first.items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["Plain thread", "Task w_a", "by-hand"]);
        assert_eq!(first.items[1].reason, "it asked at 02:00");
    }

    #[test]
    fn a_branch_without_a_thread_is_listed_without_a_link() {
        let item = only(vec![], vec![queue(vec![entry("by-hand", "merged")])]);
        assert_eq!(item.link, None);
        assert_eq!(item.place.as_deref(), Some("no thread is known for it"));
        assert_eq!(item.tokens.as_deref(), Some("Tokens unknown"));
        let gone = entry(&worker_branch("w_gone"), "merged");
        let item = only(vec![], vec![queue(vec![gone])]);
        assert_eq!(item.place.as_deref(), Some("its thread was deleted"));
    }

    #[test]
    fn a_branch_merged_again_after_a_restart_is_one_merged_task() {
        let again = WorkEntry {
            merged_at: Some(at(2027, 1, 11, 23, 50)),
            ..entry(&worker_branch("w_a"), "already_merged")
        };
        let item = only(vec![worker("w_a")], vec![queue(vec![again.clone()])]);
        assert_eq!(item.reason, "into sprint at yesterday 23:50");
        let elsewhere = WorkEntry {
            merged_at: None,
            ..again
        };
        let item = only(vec![worker("w_a")], vec![queue(vec![elsewhere])]);
        assert_eq!(item.detail(), "Merged: sprint had it already · in Sprint");
    }

    #[test]
    fn work_after_a_merge_is_not_called_merged() {
        let moved = WorkEntry {
            tip_now: Some("newer".into()),
            ..entry(&worker_branch("w_a"), "merged")
        };
        let item = only(vec![worker("w_a")], vec![queue(vec![moved])]);
        assert_eq!(item.standing, Standing::NotQueued);
        let merged = || vec![queue(vec![entry(&worker_branch("w_a"), "merged")])];
        let failed_later = WorkTask {
            run: TaskRun::Failed,
            began_at: at(2027, 1, 12, 4, 0),
            ..worker("w_a")
        };
        let item = only(vec![failed_later], merged());
        assert_eq!(item.standing, Standing::Failed);
        let failed_before = WorkTask {
            run: TaskRun::Failed,
            ..worker("w_a")
        };
        let item = only(vec![failed_before], merged());
        assert_eq!(item.standing, Standing::Merged);
    }

    #[test]
    fn a_merged_branch_with_uncommitted_files_left_is_not_called_merged() {
        let of = |work: BranchWork| {
            let mut task = worker("w_a");
            task.branch = task.branch.map(|b| TaskBranch { work, ..b });
            only(
                vec![task],
                vec![queue(vec![entry(&worker_branch("w_a"), "merged")])],
            )
        };
        let item = of(BranchWork::Uncommitted);
        assert_eq!(item.standing, Standing::NotQueued);
        assert!(item.reason.contains("did not commit"), "{}", item.reason);
        let item = of(BranchWork::Unread);
        assert_eq!(item.standing, Standing::Merged);
        assert!(
            item.reason.contains("could not be checked"),
            "{}",
            item.reason
        );
        for work in [BranchWork::Committed, BranchWork::Empty, BranchWork::Gone] {
            assert_eq!(of(work).reason, "into sprint at 03:10");
        }
    }

    #[test]
    fn work_off_the_branch_is_told_beside_what_became_of_the_branch() {
        let of = |work: BranchWork, state: Option<&str>| {
            let mut task = worker("w_a");
            task.branch = task.branch.map(|b| TaskBranch {
                work,
                elsewhere: true,
                ..b
            });
            let entries = state.map(|state| queue(vec![entry(&worker_branch("w_a"), state)]));
            let queues = entries.into_iter().collect();
            let report = told(vec![task], queues, &Live::default());
            let mut items = report.sections.into_iter().flat_map(|s| s.items);
            items
                .find(|item| item.title == "Task w_a")
                .expect("the task")
        };
        for (work, state, standing, also) in [
            (BranchWork::Empty, None, Standing::NotQueued, "finished"),
            (BranchWork::Gone, None, Standing::NotQueued, "finished"),
            (BranchWork::Committed, None, Standing::NotQueued, "added"),
            (
                BranchWork::Committed,
                Some("merged"),
                Standing::NotQueued,
                "its branch was merged (into sprint at 03:10)",
            ),
            (
                BranchWork::Unread,
                Some("merged"),
                Standing::NotQueued,
                "its branch was merged (into sprint at 03:10); its folder could not be checked",
            ),
            (
                BranchWork::Committed,
                Some("queued"),
                Standing::NotStarted,
                "it waits in the merge queue",
            ),
            (
                BranchWork::Committed,
                Some("conflict"),
                Standing::SetAside,
                "conflicts",
            ),
        ] {
            let item = of(work, state);
            assert_eq!(item.standing, standing, "{work:?} {state:?}");
            assert!(item.reason.contains(also), "{}", item.reason);
            assert!(
                item.reason.contains("left its own branch"),
                "{}",
                item.reason
            );
        }
    }

    #[test]
    fn a_stopped_queue_and_one_that_does_not_move_need_the_user() {
        let mut stopped = queue(vec![entry("b", "queued")]);
        stopped.stopped = true;
        let report = told(vec![], vec![stopped], &Live::default());
        let first = &report.sections[0].items[0];
        assert_eq!(first.link, Some(Link::MergeQueue));
        assert_eq!(first.reason, "it is stopped, and 1 branch waits");
        assert_eq!(
            report.sections[1].items[0].reason,
            "the merge queue for sprint is stopped"
        );
        let testing = WorkEntry {
            tests_started_at: Some(morning().now_ms - 50 * MIN),
            ..entry("b", "testing")
        };
        let report = told(vec![], vec![queue(vec![testing])], &Live::default());
        assert_eq!(report.headline, "Nothing needs you · 1 still working");
    }

    #[test]
    fn the_collecting_branch_passed_only_while_it_is_where_the_queue_left_it() {
        let of = |last: Option<(i64, String)>, now: Option<&str>| {
            let queue = WorkQueue {
                last_merge: last,
                collecting_now: now.map(str::to_owned),
                ..queue(vec![])
            };
            test_result(&queue, &morning())
        };
        let merged = || Some((at(2027, 1, 12, 3, 10), "top".to_owned()));
        assert!(of(merged(), Some("top")).starts_with("Tests passed at 03:10 ·"));
        assert!(of(merged(), Some("else")).starts_with("Tests unknown: the branch has changed"));
        assert!(of(None, Some("top")).starts_with("Tests unknown: the queue has merged nothing"));
        assert!(of(merged(), None).contains("could not be read now"));
    }

    #[test]
    fn unknown_tokens_say_so_and_are_never_zero() {
        let silent = TaskTokens {
            silent_turns: 2,
            ..TaskTokens::default()
        };
        let partly = TaskTokens {
            silent_turns: 1,
            ..tokens(2_000)
        };
        assert_eq!(tokens_words(TaskTokens::default()), "Tokens unknown");
        assert_eq!(tokens_words(silent), "Tokens unknown");
        assert_eq!(tokens_words(partly), "At least 2k tokens");
        assert_eq!(total_words(&[], 0), "Tokens used by these tasks: none");
        assert_eq!(
            total_words(&[silent], 1),
            "Tokens used by these tasks: unknown"
        );
        assert_eq!(
            total_words(&[tokens(1_000), partly, silent], 1),
            "Tokens used by these tasks: at least 3k, unknown for 2 tasks"
        );
    }

    #[test]
    fn an_empty_night_is_a_report_too() {
        let report = told(vec![], vec![], &Live::default());
        assert!(report.is_empty());
        assert_eq!(
            report.headline,
            "No sub-agent or worktree thread worked, and no branch was queued, since yesterday 18:00."
        );
        assert!(report.text().contains("Tokens used by these tasks: none"));
    }

    #[test]
    fn secrets_and_line_breaks_never_reach_the_report_or_its_text() {
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        let task = WorkTask {
            name: format!("Use {secret}\nnow"),
            thread_title: format!("T {secret}"),
            run: TaskRun::Failed,
            reason: Some(format!("token {secret}\u{1b}[0m {}", "x".repeat(900))),
            ..worker("w_a")
        };
        let stray = entry(&format!("feat/{secret}"), "merged");
        let report = told(vec![task], vec![queue(vec![stray])], &Live::default());
        let text = report.text();
        assert!(!text.contains(&secret), "{text}");
        assert!(text.contains("now: Failed"), "{text}");
        assert!(text.lines().all(|l| l.chars().count() < 600), "{text}");
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn a_worktree_thread_follows_its_window_and_is_cut_off_without_one() {
        let thread = || WorkTask {
            worker: None,
            parent: None,
            archived: true,
            thread: "t".into(),
            name: "Tree".into(),
            run: TaskRun::Active,
            last_at: morning().now_ms - 3 * HOUR,
            ..worker("w_a")
        };
        let item = only(vec![thread()], vec![]);
        assert_eq!(item.title, "Tree (archived)");
        assert!(item.reason.starts_with("it was cut off"));
        let live = |state| Live {
            threads: HashMap::from([("t".to_owned(), state)]),
            ..Live::default()
        };
        let standing = |state| {
            let report = told(vec![thread()], vec![], &live(state));
            report.sections[0].items[0].standing
        };
        assert_eq!(standing(AgentState::Background), Standing::Working);
        assert_eq!(standing(AgentState::Running), Standing::Stalled);
        assert_eq!(standing(AgentState::Waiting), Standing::Asks);
    }

    #[test]
    fn fifty_tasks_are_all_listed_once() {
        let ids: Vec<String> = (0..50).map(|n| format!("w_{n:02}")).collect();
        let states = ["merged", "conflict", "queued"];
        let entries = ids
            .iter()
            .enumerate()
            .map(|(n, id)| entry(&worker_branch(id), states[n % 3]))
            .collect();
        let tasks = ids.iter().map(|id| worker(id)).collect();
        let report = told(tasks, vec![queue(entries)], &Live::default());
        let listed = report.sections.iter().flat_map(|s| &s.items);
        let titles: HashSet<&str> = listed
            .filter(|i| i.standing != Standing::QueueStuck)
            .map(|i| i.title.as_str())
            .collect();
        assert_eq!(titles.len(), 50);
    }

    #[test]
    fn the_report_starts_yesterday_evening_whatever_the_hour() {
        for hour in [0, 7, 19, 23] {
            let now = at(2027, 1, 12, hour, 30);
            let days = days(now, &zone());
            assert_eq!(days.len(), DAYS as usize);
            assert_eq!(days[2].label, "Sun 10 Jan");
            let since = days[DEFAULT_DAY].at(DEFAULT_HOUR, &zone());
            assert_eq!(since, Some(at(2027, 1, 11, 18, 0)));
        }
    }

    #[test]
    fn a_clock_change_moves_no_day_and_no_duration() {
        let spring = Clock {
            now_ms: at(2027, 3, 14, 7, 0),
            zone: zone(),
        };
        let evening = days(spring.now_ms, &zone())[DEFAULT_DAY].at(DEFAULT_HOUR, &zone());
        assert_eq!(evening, Some(at(2027, 3, 13, 18, 0)));
        assert_eq!(spring.now_ms - evening.unwrap_or(0), 12 * HOUR);
        assert_eq!(spring.time(at(2027, 3, 13, 23, 30)), "yesterday 23:30");
        assert!(days(spring.now_ms, &zone())[0].at(2, &zone()).is_some());
        let autumn = Clock {
            now_ms: at(2027, 11, 7, 7, 0),
            zone: zone(),
        };
        let midnight = at(2027, 11, 7, 0, 0);
        assert_eq!(autumn.ago(midnight), "8h 00m");
        assert_eq!(autumn.time(midnight), "00:00");
        assert_eq!(autumn.time(at(2027, 10, 30, 9, 5)), "Sat 30 Oct 09:05");
    }
}
