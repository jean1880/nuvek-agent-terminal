use super::*;
use crate::chat::session::scripted_tests::minimal_env;
use crate::chat::session::surroundings::{Clock, Launcher, OnExit, OnLine, Wait};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::task::{Poll, Waker};

/// A flag a task can wait for.
#[derive(Default)]
struct Signal {
    raised: Cell<bool>,
    waker: RefCell<Option<Waker>>,
}

impl Signal {
    fn raise(&self) {
        self.raised.set(true);
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }

    /// Waits until the flag is raised, and lowers it again.
    async fn taken(&self) {
        std::future::poll_fn(|cx| {
            if self.raised.take() {
                return Poll::Ready(());
            }
            *self.waker.borrow_mut() = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}

/// What is due on a clock, by its time and then the order it was asked for.
type Waits = BTreeMap<(Duration, u64), Box<dyn FnOnce()>>;

/// A clock that moves only when the test moves it.
#[derive(Default)]
pub(super) struct SimulatedClock {
    now: Cell<Duration>,
    asked: Cell<u64>,
    waits: RefCell<Waits>,
}

impl SimulatedClock {
    pub(super) fn now(&self) -> Duration {
        self.now.get()
    }

    /// Moves to the earliest wait due by `limit` and ends it, or returns false when there is none.
    fn end_next_wait(&self, limit: Duration) -> bool {
        let Some((due, end)) = self.waits.borrow_mut().first_entry().and_then(|first| {
            let due = first.key().0;
            (due <= limit).then(|| (due, first.remove()))
        }) else {
            return false;
        };
        self.now.set(due);
        end();
        true
    }
}

impl Clock for SimulatedClock {
    fn wait(&self, span: Duration) -> Wait {
        let signal = Rc::new(Signal::default());
        let ended = signal.clone();
        self.call_after(span, Box::new(move || ended.raise()));
        Box::pin(async move { signal.taken().await })
    }

    fn call_after(&self, span: Duration, f: Box<dyn FnOnce()>) {
        let order = self.asked.get();
        self.asked.set(order + 1);
        self.waits
            .borrow_mut()
            .insert((self.now.get() + span, order), f);
    }
}

/// One thing a simulated agent does.
#[derive(Clone)]
enum Step {
    Print { after: Duration, frame: Value },
    Expect { after: Duration, frame: Value },
}

/// Reads a recording into the steps its agent took.
fn steps(recording: &str) -> Vec<Step> {
    let mut before = Duration::ZERO;
    recording
        .lines()
        .map(|line| {
            let line: Value = serde_json::from_str(line).expect("a recorded line");
            let at = Duration::from_millis(line["t_ms"].as_u64().expect("a recorded time"));
            let after = at.saturating_sub(std::mem::replace(&mut before, at));
            let frame = line["frame"].clone();
            match line["dir"].as_str() {
                Some("out") => Step::Print { after, frame },
                Some("in") => Step::Expect { after, frame },
                other => panic!("a recorded direction: {other:?}"),
            }
        })
        .collect()
}

/// What two frames must share for one to stand for the other.
fn kind(frame: &Value) -> [&Value; 3] {
    [
        &frame["type"],
        &frame["request"]["subtype"],
        &frame["response"]["response"]["behavior"],
    ]
}

/// What a simulated agent was sent and how far it is.
#[derive(Default)]
struct Progress {
    unread: RefCell<VecDeque<Value>>,
    arrived: Signal,
    unexpected: RefCell<Vec<Value>>,
    expecting: RefCell<Option<(usize, Value)>>,
    finished: Cell<bool>,
}

impl Progress {
    /// Waits for a line of the same kind as `frame`, setting the others aside.
    async fn expect(&self, step: usize, frame: &Value) -> Value {
        loop {
            while let Some(line) = self.next_line() {
                if kind(&line) == kind(frame) {
                    *self.expecting.borrow_mut() = None;
                    return line;
                }
                self.unexpected.borrow_mut().push(line);
            }
            *self.expecting.borrow_mut() = Some((step, frame.clone()));
            self.arrived.taken().await;
        }
    }

    fn next_line(&self) -> Option<Value> {
        self.unread.borrow_mut().pop_front()
    }
}

/// Plays `steps` on `clock`, under the ids the session gave its own requests.
async fn play(steps: Vec<Step>, clock: Rc<SimulatedClock>, progress: Rc<Progress>, print: OnLine) {
    let mut ids: HashMap<String, Value> = HashMap::new();
    for (index, step) in steps.into_iter().enumerate() {
        match step {
            Step::Print { after, mut frame } => {
                clock.wait(after).await;
                let answered = frame["response"]["request_id"].as_str();
                if let Some(id) = answered.and_then(|id| ids.get(id)) {
                    frame["response"]["request_id"] = id.clone();
                }
                print(&frame.to_string());
            }
            Step::Expect { after, frame } => {
                clock.wait(after).await;
                let line = progress.expect(index, &frame).await;
                if let Some(id) = frame["request_id"].as_str() {
                    ids.insert(id.to_owned(), line["request_id"].clone());
                }
            }
        }
    }
    progress.finished.set(true);
}

/// Starts simulated agents that play one recording, and keeps what each was started with.
struct SimulatedLauncher {
    clock: Rc<SimulatedClock>,
    steps: Vec<Step>,
    progress: Rc<Progress>,
    launches: RefCell<Vec<SpawnSpec>>,
}

impl Launcher for SimulatedLauncher {
    fn launch(
        &self,
        spec: &SpawnSpec,
        on_stdout: OnLine,
        _on_stderr: OnLine,
        _on_exit: OnExit,
    ) -> Result<Box<dyn AgentLink>, String> {
        self.launches.borrow_mut().push(spec.clone());
        let task = glib::spawn_future_local(play(
            self.steps.clone(),
            self.clock.clone(),
            self.progress.clone(),
            on_stdout,
        ));
        Ok(Box::new(SimulatedAgent {
            env: spec.env.clone(),
            progress: self.progress.clone(),
            task,
        }))
    }
}

/// An agent that is a task of the test's own main loop.
struct SimulatedAgent {
    env: Vec<(String, String)>,
    progress: Rc<Progress>,
    task: glib::JoinHandle<()>,
}

impl AgentLink for SimulatedAgent {
    fn is_alive(&self) -> bool {
        true
    }

    fn can_write(&self) -> bool {
        true
    }

    fn environs(&self) -> [Vec<(String, String)>; 2] {
        [self.env.clone(), Vec::new()]
    }

    fn settings_given(&self) -> Vec<String> {
        Vec::new()
    }

    fn pid(&self) -> Option<i32> {
        None
    }

    fn exit_watch(&self) -> Option<ExitWatch> {
        None
    }

    fn write_line(&self, line: &str) {
        let line = serde_json::from_str(line).expect("the session writes JSON");
        self.progress.unread.borrow_mut().push_back(line);
        self.progress.arrived.raise();
    }

    fn connect_write_failure(&self, _f: Box<dyn FnOnce(String)>) {}

    fn connect_long_line(&self, _f: Box<dyn Fn()>) {}

    fn interrupt(&self) {
        panic!("Claude is interrupted by a line, not a signal");
    }
}

impl Drop for SimulatedAgent {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A session on a simulated agent that plays a recording.
pub(super) struct Replay<'a> {
    ctx: &'a glib::MainContext,
    recording: &'a str,
    launcher: Rc<SimulatedLauncher>,
    store: Rc<Store>,
    thread: ThreadId,
    answered: Cell<Option<usize>>,
    pub(super) clock: Rc<SimulatedClock>,
    pub(super) session: Rc<ChatSession>,
    pub(super) seen: Seen,
    pub(super) home: tempfile::TempDir,
}

impl<'a> Replay<'a> {
    pub(super) const PROGRAM: &'static str = "/nonexistent/simulated-claude";

    /// Starts a Claude session whose agent plays `recording`.
    pub(super) fn of_claude(ctx: &'a glib::MainContext, recording: &'a str) -> Self {
        let home = tempfile::tempdir().expect("a private home");
        let clock = Rc::new(SimulatedClock::default());
        let launcher = Rc::new(SimulatedLauncher {
            clock: clock.clone(),
            steps: steps(recording),
            progress: Rc::default(),
            launches: RefCell::default(),
        });
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, "/work/repo");
        let (sink, seen) = make_sink();
        let session = ChatSession::build_with(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            open_session(Self::PROGRAM, vec![], "/work/repo"),
            store.clone().into(),
            thread.clone(),
            sink,
            minimal_env(home.path()),
            SessionOptions::default(),
            None,
            Surroundings {
                clock: clock.clone(),
                launcher: launcher.clone(),
            },
        );
        Self {
            ctx,
            recording,
            launcher,
            store,
            thread,
            answered: Cell::new(None),
            clock,
            session,
            seen,
            home,
        }
    }

    /// Runs everything that is ready without moving the clock.
    fn settle(&self) {
        while self.ctx.iteration(false) {}
    }

    /// Moves the clock by `span`, ending each wait on the way at its own time.
    pub(super) fn advance(&self, span: Duration) {
        let end = self.clock.now() + span;
        self.settle();
        while self.clock.end_next_wait(end) {
            self.settle();
        }
        self.clock.now.set(end);
    }

    /// Plays on to the next line the recorded user sent, or returns none at the recording's end.
    pub(super) fn next_ask(&self) -> Option<Value> {
        loop {
            self.settle();
            let expecting = self.launcher.progress.expecting.borrow().clone();
            if let Some((step, frame)) = expecting {
                if self.answered.get() != Some(step) {
                    self.answered.set(Some(step));
                    return Some(frame);
                }
            }
            if self.launcher.progress.finished.get() {
                return None;
            }
            assert!(
                self.clock.end_next_wait(Duration::MAX),
                "the agent still waits for an answer; it was sent {:?}",
                self.unexpected()
            );
        }
    }

    /// Does through the session what the recorded user did with `ask`.
    pub(super) fn answer(&self, ask: &Value) {
        match ask["type"].as_str() {
            Some("user") => {
                let text = ask["message"]["content"].as_str().expect("a prompt");
                self.session.send_prompt(text);
            }
            Some("control_response") => {
                let request = ask["response"]["request_id"].as_str().expect("a request");
                let allowed = ask["response"]["response"]["behavior"] == json!("allow");
                let decision = if allowed {
                    Decision::Allow
                } else {
                    Decision::Deny
                };
                self.session.respond_approval(request, decision);
            }
            Some("control_request") if ask["request"]["subtype"] == json!("interrupt") => {
                self.session.interrupt();
            }
            _ => panic!("no user action stands for {ask}"),
        }
    }

    /// Plays the whole recording with its user's own answers.
    pub(super) fn play_to_end(&self) {
        while let Some(ask) = self.next_ask() {
            self.answer(&ask);
        }
    }

    /// Every line the session wrote that the recording has no place for.
    pub(super) fn unexpected(&self) -> Vec<Value> {
        let progress = &self.launcher.progress;
        let mut lines = progress.unexpected.borrow().clone();
        lines.extend(progress.unread.borrow().iter().cloned());
        lines
    }

    /// What each agent was started with.
    pub(super) fn launches(&self) -> Vec<SpawnSpec> {
        self.launcher.launches.borrow().clone()
    }

    /// Everything shown and stored, with the ids the app made up numbered in order.
    pub(super) fn transcript(&self) -> String {
        let stored = self
            .store
            .events(&self.thread, None, 10_000)
            .expect("the stored events");
        let seen = self.seen.borrow();
        let events = || seen.iter().chain(stored.iter().map(|(_, event)| event));
        let mut text = events()
            .map(|event| serde_json::to_string(event).expect("an event") + "\n")
            .collect::<String>();
        let mut made_up = Vec::new();
        for id in events().filter_map(|event| event.item.as_ref()) {
            if !self.recording.contains(id.as_str()) && !made_up.contains(id) {
                made_up.push(id.clone());
                text = text.replace(id.as_str(), &format!("app-id-{}", made_up.len()));
            }
        }
        text
    }
}
