//! What the Running Agents window lists (`window/agents.rs`): every live thread and delegated
//! worker, grouped by project folder, in a stable order, with the words for each state. No GTK.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentState {
    /// An approval, question or form only the user can answer.
    Waiting,
    Running,
    Starting,
    Stopping,
    /// No turn of its own, but background work still runs.
    Background,
    /// Its process is up with nothing to do.
    Idle,
}

impl AgentState {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Waiting => "Waiting for you",
            Self::Running => "Running",
            Self::Starting => "Starting",
            Self::Stopping => "Stopping",
            Self::Background => "Background work",
            Self::Idle => "Idle",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum RowId {
    Thread(String),
    Worker { thread: String, worker: String },
}

/// What one agent's row says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Agent {
    pub(crate) name: String,
    pub(crate) agent: String,
    pub(crate) model: Option<String>,
    pub(crate) state: AgentState,
    /// When the current run started; `None` when nothing runs or it is not known.
    pub(crate) since: Option<Instant>,
}

/// A thread's own agent. `live`: it is listed even with no workers.
#[derive(Debug, Clone)]
pub(crate) struct Root {
    pub(crate) thread: String,
    pub(crate) folder: String,
    pub(crate) live: bool,
    pub(crate) agent: Agent,
}

/// A live delegated worker of `thread`'s tree.
#[derive(Debug, Clone)]
pub(crate) struct Worker {
    pub(crate) thread: String,
    pub(crate) id: String,
    pub(crate) parent: Option<String>,
    pub(crate) agent: Agent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) id: RowId,
    /// 0 for a thread, 1 for a worker it started, and so on.
    pub(crate) depth: usize,
    pub(crate) agent: Agent,
}

impl Row {
    /// "Claude · opus · Running".
    pub(crate) fn detail(&self) -> String {
        let a = &self.agent;
        let mut parts = vec![a.agent.as_str()];
        parts.extend(a.model.as_deref());
        parts.push(a.state.text());
        parts.join(" · ")
    }

    pub(crate) fn accessible_name(&self) -> String {
        let a = &self.agent;
        let kind = match self.id {
            RowId::Thread(_) => "Thread",
            RowId::Worker { .. } => "Sub-agent",
        };
        let model = a
            .model
            .as_deref()
            .map(|m| format!(" {m}"))
            .unwrap_or_default();
        format!("{kind} {}, {}{model}, {}", a.name, a.agent, a.state.text())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Group {
    pub(crate) folder: String,
    pub(crate) rows: Vec<Row>,
}

/// Groups by folder (by name, ignoring case), each thread followed by its workers depth first.
/// Nothing is ordered by state, so a row does not move as its agent works. A thread is listed
/// while it is live or has a listed worker; a worker whose starter is gone hangs from its thread,
/// and one whose thread is not listed in `roots` is left out.
pub(crate) fn group(roots: Vec<Root>, workers: Vec<Worker>) -> Vec<Group> {
    let mut by_thread: HashMap<String, Vec<Worker>> = HashMap::new();
    for worker in workers {
        by_thread
            .entry(worker.thread.clone())
            .or_default()
            .push(worker);
    }
    let mut roots: Vec<Root> = roots
        .into_iter()
        .filter(|r| r.live || by_thread.contains_key(&r.thread))
        .collect();
    roots.sort_by(|a, b| (&a.agent.name, &a.thread).cmp(&(&b.agent.name, &b.thread)));
    let mut groups: BTreeMap<(String, String), Vec<Row>> = BTreeMap::new();
    for root in roots {
        let mut tree = by_thread.remove(&root.thread).unwrap_or_default();
        tree.sort_by(|a, b| (&a.agent.name, &a.id).cmp(&(&b.agent.name, &b.id)));
        let rows = groups
            .entry((root.folder.to_lowercase(), root.folder))
            .or_default();
        rows.push(Row {
            id: RowId::Thread(root.thread),
            depth: 0,
            agent: root.agent,
        });
        push_tree(rows, &tree);
    }
    groups
        .into_iter()
        .map(|((_, folder), rows)| Group { folder, rows })
        .collect()
}

fn push_tree(rows: &mut Vec<Row>, tree: &[Worker]) {
    let known: HashSet<&str> = tree.iter().map(|w| w.id.as_str()).collect();
    let mut children: HashMap<Option<&str>, Vec<&Worker>> = HashMap::new();
    for worker in tree {
        let parent = worker.parent.as_deref().filter(|p| known.contains(p));
        children.entry(parent).or_default().push(worker);
    }
    let mut stack: Vec<(&Worker, usize)> = Vec::new();
    let push = |stack: &mut Vec<_>, list: Option<Vec<_>>, depth| {
        stack.extend(list.into_iter().flatten().rev().map(|w| (w, depth)));
    };
    push(&mut stack, children.remove(&None), 1);
    while let Some((worker, depth)) = stack.pop() {
        rows.push(Row {
            id: RowId::Worker {
                thread: worker.thread.clone(),
                worker: worker.id.clone(),
            },
            depth,
            agent: worker.agent.clone(),
        });
        push(
            &mut stack,
            children.remove(&Some(worker.id.as_str())),
            depth + 1,
        );
    }
}

/// The window's subtitle: how many agents, and how many wait for the user.
pub(crate) fn summary(groups: &[Group]) -> String {
    let rows = || groups.iter().flat_map(|g| &g.rows);
    let count = rows().count();
    let waiting = rows()
        .filter(|r| r.agent.state == AgentState::Waiting)
        .count();
    let agents = match count {
        0 => return String::new(),
        1 => "1 agent".to_owned(),
        n => format!("{n} agents"),
    };
    match waiting {
        0 => agents,
        n => format!("{agents}, {n} waiting for you"),
    }
}

/// Time in a run: "8s", "3m 05s", "1h 04m".
pub(crate) fn run_time(secs: u64) -> String {
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str, state: AgentState) -> Agent {
        Agent {
            name: name.into(),
            agent: "Claude".into(),
            model: None,
            state,
            since: None,
        }
    }

    fn root(thread: &str, folder: &str, live: bool) -> Root {
        Root {
            thread: thread.into(),
            folder: folder.into(),
            live,
            agent: agent(thread, AgentState::Idle),
        }
    }

    fn worker(thread: &str, id: &str, parent: Option<&str>) -> Worker {
        Worker {
            thread: thread.into(),
            id: id.into(),
            parent: parent.map(Into::into),
            agent: agent(id, AgentState::Running),
        }
    }

    fn names(group: &Group) -> Vec<(&str, usize)> {
        group
            .rows
            .iter()
            .map(|r| (r.agent.name.as_str(), r.depth))
            .collect()
    }

    #[test]
    fn groups_by_folder_ignoring_case() {
        let groups = group(
            vec![
                root("z", "~/beta", true),
                root("b", "~/Alpha", true),
                root("a", "~/beta", true),
            ],
            Vec::new(),
        );
        let folders: Vec<_> = groups.iter().map(|g| g.folder.as_str()).collect();
        assert_eq!(folders, ["~/Alpha", "~/beta"]);
        assert_eq!(names(&groups[1]), [("a", 0), ("z", 0)]);
    }

    #[test]
    fn workers_follow_their_starter_depth_first() {
        let groups = group(
            vec![root("t", "f", false)],
            vec![
                worker("t", "c", Some("a")),
                worker("t", "b", Some("root-worker")),
                worker("t", "a", None),
                worker("gone", "x", None),
            ],
        );
        assert_eq!(names(&groups[0]), [("t", 0), ("a", 1), ("c", 2), ("b", 1)]);
    }

    #[test]
    fn state_does_not_reorder_and_waiting_is_counted() {
        let mut second = root("b", "f", true);
        second.agent.state = AgentState::Waiting;
        let groups = group(vec![second, root("a", "f", true)], Vec::new());
        assert_eq!(names(&groups[0]), [("a", 0), ("b", 0)]);
        assert_eq!(summary(&groups), "2 agents, 1 waiting for you");
        assert_eq!(
            groups[0].rows[1].accessible_name(),
            "Thread b, Claude, Waiting for you"
        );
        assert_eq!(groups[0].rows[1].detail(), "Claude · Waiting for you");
    }

    #[test]
    fn an_ended_worker_and_its_idle_thread_leave() {
        let groups = group(vec![root("t", "f", false)], vec![worker("t", "a", None)]);
        assert_eq!(groups[0].rows.len(), 2);
        assert!(group(vec![root("t", "f", false)], Vec::new()).is_empty());
        assert_eq!(summary(&[]), "");
    }

    #[test]
    fn run_time_reads_in_the_two_largest_units() {
        assert_eq!(run_time(8), "8s");
        assert_eq!(run_time(185), "3m 05s");
        assert_eq!(run_time(3900), "1h 05m");
    }
}
