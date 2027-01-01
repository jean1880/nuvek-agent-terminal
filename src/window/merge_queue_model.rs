use std::path::{Path, PathBuf};

use agent_kit::store::{MergeEntry, MergeQueue, MergeQueueSettings, MergeState};

pub const DEFAULT_MINUTES: u64 = 60;
pub const MAX_MINUTES: u64 = 24 * 60;
pub const SHOWN_FINISHED: usize = 50;

pub const COMMAND_NOTE: &str = "The command is only ever the one typed here, never one read from \
    the repository. It runs with sh in a fresh checkout of each merged branch.";

pub const SANDBOX_NOTE: &str = "The tests run in a sandbox without network access. Tests that \
    need the network, Git LFS files or submodules will fail.";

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
            };
        };
        let folders: Vec<String> = s.readable.iter().map(|p| p.display().to_string()).collect();
        Self {
            collecting: s.collecting.clone(),
            command: s.test_command.clone(),
            minutes: s.timeout_secs.div_ceil(60).clamp(1, MAX_MINUTES),
            readable: folders.join(":"),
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

/// Says where an entry stands.
pub fn entry_words(entry: &MergeEntry, activity: &Activity) -> String {
    let busy = matches!(activity, Activity::Running | Activity::Stopping);
    match entry.state {
        MergeState::Testing | MergeState::Passed if busy => "Testing".to_owned(),
        MergeState::Queued | MergeState::Testing | MergeState::Passed => "Waiting".to_owned(),
        MergeState::Merged => "Merged".to_owned(),
        MergeState::AlreadyMerged => "Merged already, nothing to do".to_owned(),
        MergeState::Conflict => "Set aside: it conflicts with the collecting branch".to_owned(),
        MergeState::TestsFailed => match entry.exit_code {
            Some(code) => format!("Set aside: the tests failed (exit code {code})"),
            None => "Set aside: the tests were killed".to_owned(),
        },
        MergeState::TimedOut => "Set aside: the tests ran past the time limit".to_owned(),
        MergeState::Unmergeable => "Set aside: it cannot be merged".to_owned(),
    }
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
