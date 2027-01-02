use std::path::{Path, PathBuf};

use agent_kit::merge_queue::{RESOLVE_TIME, RESOLVE_TRIES};
use agent_kit::store::{MergeEntry, MergeQueue, MergeQueueSettings, MergeState};

pub const DEFAULT_MINUTES: u64 = 60;
pub const MAX_MINUTES: u64 = 24 * 60;
pub const SHOWN_FINISHED: usize = 50;

pub const COMMAND_NOTE: &str = "The command is only ever the one typed here, never one read from \
    the repository. It runs with sh in a fresh checkout of each merged branch.";

pub const SANDBOX_NOTE: &str = "The tests run in a sandbox without network access. Tests that \
    need the network, Git LFS files or submodules will fail.";

pub const RESOLVER_GONE: &str = "The agent chosen before can no longer be used for this, so no \
    agent is asked. Choose another, or save to keep it off.";

const INSTALL_NOTE: &str = "Debian or Ubuntu: sudo apt install bubblewrap\n\
    Fedora: sudo dnf install bubblewrap\n\
    Arch: sudo pacman -S bubblewrap";

/// What the user typed for a queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueForm {
    pub collecting: String,
    pub command: String,
    pub minutes: u64,
    pub readable: String,
    pub resolver: Option<String>,
}

/// What a queue is doing in this process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Activity {
    #[default]
    Idle,
    Running,
    Stopping,
    Failed(String),
}

impl QueueForm {
    /// Returns the form of a queue's settings, or an empty one.
    pub fn of(settings: Option<&MergeQueueSettings>) -> Self {
        let Some(s) = settings else {
            return Self {
                collecting: String::new(),
                command: String::new(),
                minutes: DEFAULT_MINUTES,
                readable: String::new(),
                resolver: None,
            };
        };
        let folders: Vec<String> = s.readable.iter().map(|p| p.display().to_string()).collect();
        Self {
            collecting: s.collecting.clone(),
            command: s.test_command.clone(),
            minutes: s.timeout_secs.div_ceil(60).clamp(1, MAX_MINUTES),
            readable: folders.join(":"),
            resolver: s.resolver.clone(),
        }
    }

    /// Reads the form as the settings of the queue of `repo`.
    pub fn settings(&self, repo: &Path, home: Option<&Path>) -> Result<MergeQueueSettings, String> {
        let collecting = self.collecting.trim();
        if collecting.is_empty() {
            return Err("Enter the branch that collects the finished ones".to_owned());
        }
        let command = self.command.trim();
        if command.is_empty() {
            return Err("Enter the command that tests the project".to_owned());
        }
        let readable = self
            .readable
            .split(':')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| match (part.strip_prefix('~'), home) {
                (Some(""), Some(home)) => home.to_path_buf(),
                (Some(rest), Some(home)) if rest.starts_with('/') => {
                    home.join(rest.trim_start_matches('/'))
                }
                _ => PathBuf::from(part),
            })
            .collect();
        Ok(MergeQueueSettings {
            repo: repo.to_path_buf(),
            collecting: collecting.to_owned(),
            test_command: command.to_owned(),
            timeout_secs: self.minutes.clamp(1, MAX_MINUTES) * 60,
            readable,
            resolver: self.resolver.clone(),
        })
    }
}

/// Says how to install what the sandbox needs, after `why` it cannot run.
pub fn sandbox_missing(why: &str) -> String {
    format!("{why}\n{INSTALL_NOTE}")
}

/// Returns the name of a project, which is that of its folder.
pub fn project_name(repo: &Path) -> String {
    repo.file_name().map_or_else(
        || repo.display().to_string(),
        |n| n.to_string_lossy().into(),
    )
}

/// Returns the name of a project, with its path when another of `repos` has the same name.
pub fn project_label<'a>(repo: &Path, mut repos: impl Iterator<Item = &'a Path>) -> String {
    let name = project_name(repo);
    if repos.any(|other| other != repo && project_name(other) == name) {
        format!("{name} ({})", repo.display())
    } else {
        name
    }
}

/// Says what the agent that resolves conflicts may do and what it costs.
pub fn resolver_note() -> String {
    format!(
        "When a branch conflicts, or fails the tests only together with the collecting branch, \
         this agent tries to make one of the two. It uses that agent’s quota: at most \
         {RESOLVE_TRIES} tries for a branch, {} minutes each. It may only edit files, in a \
         worktree of its own. Its answer is merged only if it keeps every test of both sides and \
         all tests pass.",
        RESOLVE_TIME.as_secs() / 60
    )
}

/// Returns the choices of agent, each with its profile, and which one is `chosen`: Off when it is not offered.
pub fn resolver_choices(
    profiles: Vec<(String, String)>,
    chosen: Option<&str>,
) -> (Vec<(Option<String>, String)>, usize) {
    let mut choices = vec![(None, "Off".to_owned())];
    choices.extend(profiles.into_iter().map(|(id, name)| (Some(id), name)));
    let at = choices.iter().position(|(id, _)| id.as_deref() == chosen);
    (choices, at.unwrap_or(0))
}

/// Returns whether an agent was asked to resolve an entry.
pub fn agent_was_asked(entry: &MergeEntry) -> bool {
    entry.resolution.tries > 0 || entry.resolution.answer.is_some()
}

/// Returns whether an agent made the merge commit that was merged.
fn merged_by_agent(entry: &MergeEntry) -> bool {
    entry.resolution.answer.is_some() && entry.resolution.answer == entry.merge_commit
}

/// Says where an entry stands.
pub fn entry_words(entry: &MergeEntry, activity: &Activity) -> String {
    let busy = matches!(activity, Activity::Running | Activity::Stopping);
    let tries = entry.resolution.tries;
    let words = match entry.state {
        MergeState::Queued if busy && entry.resolution.working => {
            return format!("An agent is resolving it (try {tries} of {RESOLVE_TRIES})");
        }
        MergeState::Testing | MergeState::Passed if busy && entry.resolution.answer.is_some() => {
            return "Testing the agent’s answer".to_owned();
        }
        MergeState::Testing | MergeState::Passed if busy => "Testing".to_owned(),
        MergeState::Queued | MergeState::Testing | MergeState::Passed => "Waiting".to_owned(),
        MergeState::Merged if merged_by_agent(entry) => "Merged as an agent resolved it".to_owned(),
        MergeState::Merged => "Merged".to_owned(),
        MergeState::AlreadyMerged => "Merged already, nothing to do".to_owned(),
        MergeState::Conflict => "Set aside: it conflicts with the collecting branch".to_owned(),
        MergeState::TestsFailed => match entry.exit_code {
            Some(code) => format!("Set aside: the tests failed (exit code {code})"),
            None => "Set aside: the tests were killed".to_owned(),
        },
        MergeState::TimedOut => "Set aside: the tests ran past the time limit".to_owned(),
        MergeState::Unmergeable => "Set aside: it cannot be merged".to_owned(),
    };
    match (words.starts_with("Set aside"), tries) {
        (true, 1) => format!("{words}; an agent tried once to resolve it"),
        (true, 2..) => format!("{words}; an agent tried {tries} times to resolve it"),
        _ => words,
    }
}

/// Returns what an entry has to tell: why no answer was taken, the tests an agent changed, and the output.
pub fn entry_details(entry: &MergeEntry) -> String {
    let output = entry.output_tail.trim_end();
    let resolution = &entry.resolution;
    let mut parts = Vec::new();
    if !resolution.note.trim().is_empty() {
        let about = if agent_was_asked(entry) {
            "Agent"
        } else {
            "No agent worked on it"
        };
        parts.push(format!("{about}:\n{}", resolution.note.trim_end()));
    }
    if !resolution.test_changes.trim().is_empty() {
        let changes = resolution.test_changes.trim_end();
        parts.push(format!(
            "What the agent changed in files with tests:\n{changes}"
        ));
    }
    match (output.trim().is_empty(), parts.is_empty()) {
        (true, _) => {}
        (false, true) => parts.push(output.to_owned()),
        (false, false) => parts.push(format!("Output:\n{output}")),
    }
    parts.join("\n\n")
}

/// Says what a queue is doing.
pub fn queue_words(queue: &MergeQueue, waiting: usize, activity: &Activity) -> String {
    let left = match waiting {
        0 => "no branch waits".to_owned(),
        1 => "1 branch left".to_owned(),
        n => format!("{n} branches left"),
    };
    match activity {
        Activity::Running => format!("Running, {left}"),
        Activity::Stopping => "Stopping…".to_owned(),
        Activity::Failed(why) => format!("Could not go on, {left}: {why}"),
        Activity::Idle if queue.stopped => format!("Stopped, {left}"),
        Activity::Idle => format!("Idle, {left}"),
    }
}

/// Orders entries for the list: the unfinished in queue order, then the newest finished.
pub fn listed(entries: Vec<MergeEntry>) -> Vec<MergeEntry> {
    let (finished, mut shown): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|e| e.state.is_final());
    shown.extend(finished.into_iter().rev().take(SHOWN_FINISHED));
    shown
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn entry(id: i64, state: MergeState) -> MergeEntry {
        MergeEntry {
            id,
            queue_id: "q".into(),
            branch: format!("feat/{id}"),
            branch_tip: "a".repeat(40),
            state,
            before_commit: None,
            merge_commit: None,
            after_commit: None,
            test_command: None,
            exit_code: None,
            output_tail: String::new(),
            queued_at: 0,
            tests_started_at: None,
            tests_ended_at: None,
            finished_at: None,
            resolution: Default::default(),
        }
    }

    #[test]
    fn projects_of_one_name_are_told_apart_by_their_paths() {
        let repos = ["/a/app", "/b/app", "/a/site"].map(Path::new);
        let label = |repo: &str| project_label(Path::new(repo), repos.into_iter());
        assert_eq!(label("/a/app"), "app (/a/app)");
        assert_eq!(label("/b/app"), "app (/b/app)");
        assert_eq!(label("/a/site"), "site");
    }

    #[test]
    fn a_form_reads_back_what_it_was_filled_with() {
        let form = QueueForm {
            collecting: " sprint ".into(),
            command: " make test ".into(),
            minutes: 5,
            readable: "~/.cargo: ~/.rustup ::/opt/tools:~other".into(),
            resolver: Some("claude".into()),
        };
        let repo = Path::new("/r/main");
        let read = form
            .settings(repo, Some(Path::new("/home/u")))
            .expect("settings");
        assert_eq!(read.collecting, "sprint");
        assert_eq!(read.test_command, "make test");
        assert_eq!(read.timeout_secs, 300);
        assert_eq!(
            read.readable,
            ["/home/u/.cargo", "/home/u/.rustup", "/opt/tools", "~other"].map(PathBuf::from)
        );
        let again = QueueForm::of(Some(&read)).settings(repo, None);
        assert_eq!(again, Ok(read));
        for blank in [
            QueueForm {
                collecting: " ".into(),
                ..form.clone()
            },
            QueueForm {
                command: String::new(),
                ..form
            },
        ] {
            assert!(blank.settings(repo, None).is_err());
        }
    }

    #[test]
    fn an_entry_says_what_an_agent_did_about_it() {
        let mut e = entry(1, MergeState::Queued);
        assert_eq!(entry_details(&e), "");
        e.output_tail = "tested\n".into();
        assert_eq!(entry_details(&e), "tested");
        e.resolution.tries = 1;
        e.resolution.working = true;
        let running = entry_words(&e, &Activity::Running);
        assert_eq!(running, "An agent is resolving it (try 1 of 2)");
        assert_eq!(entry_words(&e, &Activity::Idle), "Waiting");
        e.resolution.working = false;
        e.resolution.answer = Some("c".into());
        e.resolution.test_changes = "+ test".into();
        e.merge_commit = Some("c".into());
        e.state = MergeState::Testing;
        let testing = entry_words(&e, &Activity::Running);
        assert_eq!(testing, "Testing the agent’s answer");
        e.state = MergeState::Merged;
        let merged = entry_words(&e, &Activity::Idle);
        assert_eq!(merged, "Merged as an agent resolved it");
        e.state = MergeState::Conflict;
        e.resolution.tries = 2;
        e.resolution.note = "It left a test out.".into();
        assert!(entry_words(&e, &Activity::Idle).ends_with("tried 2 times to resolve it"));
        assert_eq!(
            entry_details(&e),
            "Agent:\nIt left a test out.\n\nWhat the agent changed in files with tests:\n+ test\n\n\
             Output:\ntested"
        );
    }

    #[test]
    fn an_entry_no_agent_worked_on_does_not_say_one_did() {
        let mut e = entry(1, MergeState::Conflict);
        assert!(!agent_was_asked(&e));
        e.resolution.note = "Sub-agents cannot run now.".into();
        assert!(!agent_was_asked(&e));
        assert_eq!(
            entry_details(&e),
            "No agent worked on it:\nSub-agents cannot run now."
        );
        assert!(!entry_words(&e, &Activity::Idle).contains("an agent"));
        e.resolution.tries = 1;
        assert!(agent_was_asked(&e));
    }

    #[test]
    fn no_agent_is_chosen_until_the_user_does_and_one_not_offered_reads_as_off() {
        let offered = || vec![("claude".to_owned(), "Claude".to_owned())];
        let (choices, at) = resolver_choices(offered(), None);
        assert_eq!(
            (choices[at].clone(), choices.len()),
            ((None, "Off".into()), 2)
        );
        let (_, at) = resolver_choices(offered(), Some("claude"));
        assert_eq!(at, 1);
        let (choices, at) = resolver_choices(offered(), Some("gone"));
        assert_eq!((at, choices.len()), (0, 2));
    }

    #[test]
    fn an_entry_is_waiting_testing_merged_or_set_aside() {
        for state in MergeState::ALL {
            let running = entry_words(&entry(1, state), &Activity::Running);
            let idle = entry_words(&entry(1, state), &Activity::Idle);
            let (now, later) = match state {
                MergeState::Queued => ("Waiting", "Waiting"),
                MergeState::Testing | MergeState::Passed => ("Testing", "Waiting"),
                MergeState::Merged | MergeState::AlreadyMerged => ("Merged", "Merged"),
                MergeState::Conflict
                | MergeState::TestsFailed
                | MergeState::TimedOut
                | MergeState::Unmergeable => ("Set aside", "Set aside"),
            };
            assert!(running.starts_with(now), "{running}");
            assert!(idle.starts_with(later), "{idle}");
        }
    }

    #[test]
    fn unfinished_entries_come_first_and_old_finished_ones_are_left_out() {
        let mut entries: Vec<MergeEntry> = (0..SHOWN_FINISHED as i64 + 5)
            .map(|id| entry(id, MergeState::Merged))
            .collect();
        entries.push(entry(100, MergeState::Testing));
        entries.push(entry(101, MergeState::Queued));
        let shown = listed(entries);
        assert_eq!(shown.len(), SHOWN_FINISHED + 2);
        let first: Vec<i64> = shown.iter().take(3).map(|e| e.id).collect();
        assert_eq!(first, [100, 101, SHOWN_FINISHED as i64 + 4]);
    }

    #[test]
    fn a_stopped_queue_and_a_failed_one_say_so() {
        let mut queue = MergeQueue {
            id: "q".into(),
            settings: QueueForm {
                collecting: "sprint".into(),
                command: "true".into(),
                minutes: 1,
                readable: String::new(),
                resolver: None,
            }
            .settings(Path::new("/r"), None)
            .expect("settings"),
            stopped: true,
        };
        assert_eq!(
            queue_words(&queue, 2, &Activity::Idle),
            "Stopped, 2 branches left"
        );
        queue.stopped = false;
        let failed = Activity::Failed("no sandbox".into());
        assert!(queue_words(&queue, 1, &failed).ends_with("1 branch left: no sandbox"));
        assert!(sandbox_missing("Not installed.").contains("sudo apt install bubblewrap"));
    }
}
