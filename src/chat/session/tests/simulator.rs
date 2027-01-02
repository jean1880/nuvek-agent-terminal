use super::faults::{Fault, FaultKind};
use super::*;
use crate::always_allow::{Checked, HiddenCheck};
use crate::chat::session::scripted_tests::minimal_env;
use crate::chat::session::surroundings::{Checker, Clock, Launcher, OnExit, OnLine, Wait};
use crate::testutil::seeds::Failure;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Poll, Waker};

mod rules;

const WRITE_FAILURE_GRACE: Duration = Duration::from_secs(1);
const MOST_ACTS: usize = 40;
const MOST_WAITS: u64 = 20_000;
const MOST_TURNS_OF_THE_LOOP: usize = 100_000;

static PANICS_ELSEWHERE: Mutex<Vec<Failure>> = Mutex::new(Vec::new());

thread_local! {
    static SIMULATES: Cell<bool> = const { Cell::new(false) };
    static PANICS: RefCell<Vec<Failure>> = const { RefCell::new(Vec::new()) };
}

/// Keeps every panic from now on, since the main loop and the worker threads drop theirs.
pub(super) fn keep_panics() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let panic = Failure::of_panic(info);
            if SIMULATES.get() {
                PANICS.with(|panics| panics.borrow_mut().push(panic));
            } else if let Ok(mut elsewhere) = PANICS_ELSEWHERE.lock() {
                elsewhere.push(panic);
            }
            usual(info);
        }));
    });
    SIMULATES.set(true);
    PANICS.take();
}

/// Takes every panic of the threads that run no simulation.
pub(super) fn panics_elsewhere() -> Vec<Failure> {
    std::mem::take(&mut *PANICS_ELSEWHERE.lock().expect("the panics"))
}

/// The first panic of this thread since [`keep_panics`].
fn first_panic() -> Option<Failure> {
    PANICS.with(|panics| panics.borrow().first().cloned())
}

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
        assert!(order < MOST_WAITS, "never settled: it keeps waiting");
        self.asked.set(order + 1);
        self.waits
            .borrow_mut()
            .insert((self.now.get() + span, order), f);
    }
}

/// One thing a simulated agent does.
#[derive(Clone)]
pub(super) enum Step {
    Print { after: Duration, frame: Value },
    Expect { after: Duration, frame: Value },
}

impl Step {
    fn frame(&self) -> &Value {
        match self {
            Self::Print { frame, .. } | Self::Expect { frame, .. } => frame,
        }
    }

    fn frame_mut(&mut self) -> &mut Value {
        match self {
            Self::Print { frame, .. } | Self::Expect { frame, .. } => frame,
        }
    }

    /// Whether the agent waits here for a line of type `of`.
    fn expects(&self, of: &str) -> bool {
        matches!(self, Self::Expect { frame, .. } if frame["type"] == of)
    }

    /// Whether the agent waits here for the user's answer to an approval.
    pub(super) fn expects_an_answer(&self) -> bool {
        matches!(self, Self::Expect { frame, .. } if is_answer(frame))
    }

    pub(super) fn line(&self) -> String {
        self.frame().to_string()
    }
}

/// Whether a line is the user's answer to an approval.
fn is_answer(frame: &Value) -> bool {
    frame["type"] == "control_response" || frame["result"]["decision"].is_string()
}

/// The user's message that a line to an agent carries.
fn message_in(frame: &Value) -> Option<&str> {
    if frame["type"] == "user" {
        return frame["message"]["content"].as_str();
    }
    let text = &frame["params"]["input"][0]["text"];
    text.as_str().filter(|_| frame["method"] == "turn/start")
}

/// Whether a line asks the agent to stop its turn.
fn is_interrupt(frame: &Value) -> bool {
    frame["request"]["subtype"] == "interrupt" || frame["method"] == "turn/interrupt"
}

/// What an agent says to the message `text` once its recording is over.
fn answer_to(text: &str) -> String {
    format!("You wrote: {text}")
}

/// What an agent prints for `line`, a message or an interrupt its recording has no place for.
fn reply_to(line: &Value) -> Vec<Value> {
    let id = &line["id"];
    let thread = &line["params"]["threadId"];
    if is_interrupt(line) {
        if line["method"].is_string() {
            let turn =
                json!({"id": line["params"]["turnId"], "items": [], "status": "interrupted"});
            return vec![
                json!({"id": id, "result": {}}),
                json!({"method": "turn/completed", "params": {"threadId": thread, "turn": turn}}),
            ];
        }
        let response = json!({"subtype": "success", "request_id": line["request_id"]});
        return vec![
            json!({"type": "control_response", "response": response}),
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true}),
        ];
    }
    let Some(text) = message_in(line) else {
        return Vec::new();
    };
    let (answer, own_id) = (answer_to(text), text.replace(' ', "-"));
    if line["method"].is_null() {
        let content = json!([{"type": "text", "text": answer}]);
        let message = json!({"id": own_id, "role": "assistant", "content": content});
        return vec![
            json!({"type": "assistant", "uuid": own_id, "message": message}),
            json!({"type": "result", "subtype": "success", "is_error": false}),
        ];
    }
    let turn = |status: &str| json!({"id": own_id, "items": [], "status": status});
    let item = json!({"type": "agentMessage", "id": format!("of-{own_id}"), "text": answer});
    let of_turn = json!({"threadId": thread, "turnId": own_id, "item": item});
    vec![
        json!({"id": id, "result": {"turn": turn("inProgress")}}),
        json!({"method": "turn/started", "params": {"threadId": thread, "turn": turn("inProgress")}}),
        json!({"method": "item/started", "params": of_turn}),
        json!({"method": "item/completed", "params": of_turn}),
        json!({"method": "turn/completed", "params": {"threadId": thread, "turn": turn("completed")}}),
    ]
}

/// Whether the recorded agent is Codex.
pub(super) fn is_codex(steps: &[Step]) -> bool {
    steps
        .iter()
        .any(|step| step.frame()["method"] == "thread/start")
}

/// Reads a recording into the steps its agent took.
pub(super) fn steps(recording: &str) -> Vec<Step> {
    let mut before = Duration::ZERO;
    recording
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("a recorded line"))
        .filter(|line| line["dir"] != "meta")
        .map(|line| {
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

/// Adds `suffix` to every id in `value` but those in `kept`, so a later start repeats none.
fn rename_ids(value: &mut Value, kept: &[String], suffix: &str) {
    const IDS: [&str; 8] = [
        "id",
        "itemId",
        "turnId",
        "uuid",
        "request_id",
        "tool_use_id",
        "toolUseID",
        "parent_tool_use_id",
    ];
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                match field {
                    Value::String(id) if IDS.contains(&name.as_str()) && !kept.contains(id) => {
                        id.push_str(suffix);
                    }
                    other => rename_ids(other, kept, suffix),
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                rename_ids(value, kept, suffix);
            }
        }
        _ => {}
    }
}

/// The steps the agent's start number `launch` takes under `faults`.
fn steps_of_launch(recorded: &[Step], launch: usize, faults: &[Fault]) -> Vec<Step> {
    let mut steps = recorded.to_vec();
    if launch > 0 {
        let kept = |step: &Step| {
            let id = if step.expects("control_request") {
                &step.frame()["request_id"]
            } else {
                &step.frame()["result"]["thread"]["id"]
            };
            id.as_str().map(str::to_owned)
        };
        let kept: Vec<String> = recorded.iter().filter_map(kept).collect();
        for step in &mut steps {
            rename_ids(step.frame_mut(), &kept, &format!("-launch-{launch}"));
        }
    }
    for fault in faults.iter().filter(|f| f.kind == FaultKind::Swap) {
        if let Some([Step::Print { frame: one, .. }, Step::Print { frame: two, .. }]) =
            steps.get_mut(fault.step..fault.step + 2)
        {
            std::mem::swap(one, two);
        }
    }
    steps
}

/// What two frames must share for one to stand for the other.
fn kind(frame: &Value) -> [Option<&str>; 5] {
    let method = match frame["method"].as_str() {
        Some("thread/resume") => Some("thread/start"),
        other => other,
    };
    [
        method,
        frame["type"].as_str(),
        frame["request"]["subtype"].as_str(),
        frame["response"]["response"]["behavior"].as_str(),
        frame["result"]["decision"].as_str(),
    ]
}

/// What becomes of a line written to a simulated agent.
#[derive(Clone, Copy, PartialEq)]
enum Stdin {
    Read,
    Unread,
    Closed,
    Broken,
}

/// Takes why a write to an agent failed.
type OnWriteFailure = Box<dyn FnOnce(String)>;

/// One start of a simulated agent: what it was sent and how far it is.
struct AgentState {
    clock: Rc<SimulatedClock>,
    alive: Cell<bool>,
    stdin: Cell<Stdin>,
    messages: RefCell<Vec<String>>,
    unread: RefCell<VecDeque<Value>>,
    arrived: Signal,
    unexpected: RefCell<Vec<Value>>,
    expecting: RefCell<Option<(usize, Value)>>,
    finished: Cell<bool>,
    hung: Cell<bool>,
    wants_asking: Cell<Option<Fault>>,
    unread_from_now: Cell<Option<Fault>>,
    fired: RefCell<Vec<Fault>>,
    print: OnLine,
    on_exit: RefCell<Option<OnExit>>,
    on_write_failure: RefCell<Option<OnWriteFailure>>,
}

impl AgentState {
    /// Waits for a line of the same kind as `frame`, or returns none when it is stopped instead.
    async fn expect(&self, step: usize, frame: &Value) -> Option<Value> {
        loop {
            while let Some(line) = self.next_line() {
                if kind(&line) == kind(frame) {
                    *self.expecting.borrow_mut() = None;
                    return Some(line);
                }
                if is_interrupt(&line) {
                    *self.expecting.borrow_mut() = None;
                    self.reply(line);
                    return None;
                }
                self.unexpected.borrow_mut().push(line);
            }
            *self.expecting.borrow_mut() = Some((step, frame.clone()));
            self.arrived.taken().await;
        }
    }

    /// Prints what the agent answers `line` with, or sets the line aside.
    fn reply(&self, line: Value) {
        let answer = reply_to(&line);
        if answer.is_empty() {
            self.unexpected.borrow_mut().push(line);
        }
        for frame in answer {
            (self.print)(&frame.to_string());
        }
    }

    /// Answers whatever it is sent from now on.
    async fn serve(&self) {
        loop {
            while let Some(line) = self.next_line() {
                self.reply(line);
            }
            self.arrived.taken().await;
        }
    }

    /// Whether the agent takes in what it is sent and can answer.
    fn answers(&self) -> bool {
        self.alive.get() && !self.hung.get() && self.stdin.get() == Stdin::Read
    }

    fn next_line(&self) -> Option<Value> {
        self.unread.borrow_mut().pop_front()
    }

    /// Ends the process, and tells the session unless it was told.
    fn exit(&self, code: Option<i32>) {
        self.alive.set(false);
        let on_exit = self.on_exit.borrow_mut().take();
        if let Some(on_exit) = on_exit {
            on_exit(code);
        }
    }

    /// Takes the line the way the state of stdin says.
    fn take_line(self: &Rc<Self>, line: &str) {
        self.fired.borrow_mut().extend(self.unread_from_now.take());
        let line: Value = serde_json::from_str(line).expect("the session writes JSON");
        if let Some(text) = message_in(&line) {
            self.messages.borrow_mut().push(text.to_owned());
        }
        match self.stdin.get() {
            Stdin::Read => {
                self.unread.borrow_mut().push_back(line);
                self.arrived.raise();
            }
            Stdin::Closed => {
                self.stdin.set(Stdin::Broken);
                let agent = self.clone();
                let grace = self.clock.wait(WRITE_FAILURE_GRACE);
                glib::spawn_future_local(async move {
                    grace.await;
                    let report = agent.on_write_failure.borrow_mut().take();
                    if let Some(report) = report.filter(|_| agent.alive.get()) {
                        report("Broken pipe".to_owned());
                    }
                });
            }
            Stdin::Unread | Stdin::Broken => {}
        }
    }

    /// Plays `steps` under `faults`, with the ids the session gave its own requests.
    async fn play(self: Rc<Self>, steps: Vec<Step>, faults: Vec<Fault>) {
        let mut ids: HashMap<String, Value> = HashMap::new();
        for (index, step) in steps.into_iter().enumerate() {
            if let Step::Print { after, .. } = &step {
                self.clock.wait(*after).await;
            }
            for fault in faults.iter().filter(|f| f.step == index) {
                match fault.kind {
                    FaultKind::Exit { printed, code } => {
                        let line = step.line();
                        let printed = &line.as_bytes()[..printed.min(line.len())];
                        if matches!(step, Step::Print { .. }) && !printed.is_empty() {
                            (self.print)(&String::from_utf8_lossy(printed));
                        }
                        self.fired.borrow_mut().push(fault.clone());
                        self.exit(code);
                        return;
                    }
                    FaultKind::ExitAfter { by_ms, code } => {
                        self.clock.wait(Duration::from_millis(by_ms)).await;
                        self.fired.borrow_mut().push(fault.clone());
                        self.exit(code);
                        return;
                    }
                    FaultKind::Hang => {
                        self.fired.borrow_mut().push(fault.clone());
                        self.hung.set(true);
                        return;
                    }
                    FaultKind::StdinStops { closed } => {
                        if self.unread.take().is_empty() {
                            self.unread_from_now.set(Some(fault.clone()));
                        } else {
                            self.fired.borrow_mut().push(fault.clone());
                        }
                        self.stdin
                            .set(if closed { Stdin::Closed } else { Stdin::Unread });
                    }
                    FaultKind::LateReply { .. } => self.wants_asking.set(Some(fault.clone())),
                    FaultKind::LateAnswer { .. }
                    | FaultKind::RefusedStart
                    | FaultKind::SlowCheck { .. }
                    | FaultKind::Swap => {}
                }
            }
            match step {
                Step::Print { mut frame, .. } => {
                    let answered = frame["response"]["request_id"].as_str();
                    if let Some(id) = answered.and_then(|id| ids.get(id)) {
                        frame["response"]["request_id"] = id.clone();
                    }
                    if frame["result"].is_object() {
                        if let Some(id) = ids.get(&frame["id"].to_string()) {
                            frame["id"] = id.clone();
                        }
                    }
                    let refused = |f: &&Fault| f.kind == FaultKind::RefusedStart && f.step == index;
                    if let Some(fault) = faults.iter().find(refused) {
                        self.fired.borrow_mut().push(fault.clone());
                        frame = json!({"id": frame["id"], "error": {"message": "not now"}});
                    }
                    (self.print)(&frame.to_string());
                    let swapped = faults
                        .iter()
                        .filter(|f| f.kind == FaultKind::Swap && f.step + 1 == index);
                    self.fired.borrow_mut().extend(swapped.cloned());
                }
                Step::Expect { after, frame } => {
                    self.clock.wait(after).await;
                    let Some(line) = self.expect(index, &frame).await else {
                        break;
                    };
                    if let Some(id) = frame["request_id"].as_str() {
                        ids.insert(id.to_owned(), line["request_id"].clone());
                    }
                    if frame["id"].is_number() && frame["method"].is_string() {
                        ids.insert(frame["id"].to_string(), line["id"].clone());
                    }
                }
            }
        }
        self.finished.set(true);
        self.serve().await;
    }
}

/// Starts simulated agents that play one recording, and keeps what each was started with.
struct SimulatedLauncher {
    clock: Rc<SimulatedClock>,
    steps: Vec<Step>,
    faults: Vec<Fault>,
    agents: RefCell<Vec<Rc<AgentState>>>,
    launches: RefCell<Vec<SpawnSpec>>,
}

impl Launcher for SimulatedLauncher {
    fn launch(
        &self,
        spec: &SpawnSpec,
        on_stdout: OnLine,
        _on_stderr: OnLine,
        on_exit: OnExit,
    ) -> Result<Box<dyn AgentLink>, String> {
        let launch = self.agents.borrow().len();
        let faults: Vec<Fault> = self
            .faults
            .iter()
            .filter(|fault| fault.launch == launch)
            .cloned()
            .collect();
        let state = Rc::new(AgentState {
            clock: self.clock.clone(),
            alive: Cell::new(true),
            stdin: Cell::new(Stdin::Read),
            messages: RefCell::default(),
            unread: RefCell::default(),
            arrived: Signal::default(),
            unexpected: RefCell::default(),
            expecting: RefCell::default(),
            finished: Cell::new(false),
            hung: Cell::new(false),
            wants_asking: Cell::new(None),
            unread_from_now: Cell::new(None),
            fired: RefCell::default(),
            print: on_stdout,
            on_exit: RefCell::new(Some(on_exit)),
            on_write_failure: RefCell::default(),
        });
        self.launches.borrow_mut().push(spec.clone());
        self.agents.borrow_mut().push(state.clone());
        let steps = steps_of_launch(&self.steps, launch, &faults);
        let task = glib::spawn_future_local(state.clone().play(steps, faults));
        Ok(Box::new(SimulatedAgent {
            env: spec.env.clone(),
            state,
            task,
        }))
    }
}

impl Checker for SimulatedLauncher {
    fn check(&self, check: HiddenCheck) -> Pin<Box<dyn Future<Output = Checked>>> {
        let agents = self.agents.borrow();
        let slow = self.faults.iter().find_map(|fault| match fault.kind {
            FaultKind::SlowCheck { by_ms } if fault.launch + 1 == agents.len() => {
                agents[fault.launch].fired.borrow_mut().push(fault.clone());
                Some(by_ms)
            }
            _ => None,
        });
        let wait = self.clock.wait(Duration::from_millis(slow.unwrap_or(0)));
        Box::pin(async move {
            wait.await;
            check.unproved()
        })
    }
}

/// The cards that wait for the user, each with the agent that asked, and the newest one shown.
#[derive(Default)]
struct Cards {
    open: BTreeMap<String, Rc<AgentState>>,
    newest: Option<String>,
}

impl Cards {
    /// Notes what an event does to a card, `agent` being the one started last.
    fn note(&mut self, shown: &Envelope, agent: Option<Rc<AgentState>>) {
        use agent_core::event::QuestionSource;
        let Some(request) = shown.request.clone() else {
            return;
        };
        match &shown.event {
            Event::QuestionRequested {
                source: QuestionSource::Reply,
                ..
            } => {}
            Event::ApprovalRequested { .. }
            | Event::QuestionRequested { .. }
            | Event::FormRequested { .. } => {
                self.newest = Some(request.clone());
                self.open.extend(agent.map(|agent| (request, agent)));
            }
            Event::ApprovalResolved { .. }
            | Event::ApprovalExpired
            | Event::QuestionResolved { .. }
            | Event::FormResolved { .. } => {
                self.open.remove(&request);
            }
            _ => {}
        }
    }
}

/// An agent that is a task of the test's own main loop.
struct SimulatedAgent {
    env: Vec<(String, String)>,
    state: Rc<AgentState>,
    task: glib::JoinHandle<()>,
}

impl AgentLink for SimulatedAgent {
    fn is_alive(&self) -> bool {
        self.state.alive.get()
    }

    fn can_write(&self) -> bool {
        self.state.alive.get() && self.state.stdin.get() != Stdin::Broken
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
        if self.state.alive.get() {
            self.state.take_line(line);
        }
    }

    fn connect_write_failure(&self, f: Box<dyn FnOnce(String)>) {
        *self.state.on_write_failure.borrow_mut() = Some(f);
    }

    fn connect_long_line(&self, _f: Box<dyn Fn()>) {}

    fn interrupt(&self) {
        panic!("the agent is interrupted by a line, not a signal");
    }
}

impl Drop for SimulatedAgent {
    fn drop(&mut self) {
        self.task.abort();
        if self.state.alive.replace(false) {
            let state = self.state.clone();
            glib::spawn_future_local(async move { state.exit(None) });
        }
    }
}

/// Where a replay stands once nothing more happens by itself.
enum Pause {
    Ask {
        launch: usize,
        step: usize,
        frame: Value,
    },
    Finished,
    Silent,
}

/// What a run under faults came to.
#[derive(Debug, PartialEq)]
pub(super) struct Run {
    pub(super) transcript: String,
    pub(super) launches: usize,
    pub(super) took: Duration,
    pub(super) replies: Vec<Result<Value, String>>,
    pub(super) fired: Vec<Fault>,
    pub(super) broken: Vec<Failure>,
}

impl Run {
    /// The first rule it broke in a way that is not in `known`.
    pub(super) fn unknown(&self, known: &[&str]) -> Option<&Failure> {
        self.broken
            .iter()
            .find(|failure| !known.contains(&failure.to_string().as_str()))
    }
}

/// A session on a simulated agent that plays a recording.
pub(super) struct Replay<'a> {
    ctx: &'a glib::MainContext,
    recording: &'a str,
    launcher: Rc<SimulatedLauncher>,
    store: Rc<Store>,
    thread: ThreadId,
    answered: Cell<Option<(usize, usize)>>,
    sent: RefCell<Vec<String>>,
    helped: Cell<usize>,
    broken: RefCell<Vec<Failure>>,
    cards: Rc<RefCell<Cards>>,
    replies: Rc<RefCell<Vec<Result<Value, String>>>>,
    pub(super) clock: Rc<SimulatedClock>,
    pub(super) session: Rc<ChatSession>,
    pub(super) seen: Seen,
    pub(super) home: tempfile::TempDir,
}

impl<'a> Replay<'a> {
    pub(super) const PROGRAM: &'static str = "/nonexistent/simulated-claude";

    /// Starts a Claude session whose agent plays `recording`.
    pub(super) fn of_claude(ctx: &'a glib::MainContext, recording: &'a str) -> Self {
        Self::with_faults(ctx, recording, &[])
    }

    /// Starts a session whose agent plays `recording` under `faults`.
    pub(super) fn with_faults(
        ctx: &'a glib::MainContext,
        recording: &'a str,
        faults: &[Fault],
    ) -> Self {
        keep_panics();
        let home = tempfile::tempdir().expect("a private home");
        let clock = Rc::new(SimulatedClock::default());
        let launcher = Rc::new(SimulatedLauncher {
            clock: clock.clone(),
            steps: steps(recording),
            faults: faults.to_vec(),
            agents: RefCell::default(),
            launches: RefCell::default(),
        });
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, "/work/repo");
        let (sink, seen) = make_sink();
        let cards: Rc<RefCell<Cards>> = Rc::default();
        let sink: EnvelopeSink = {
            let (cards, launcher) = (cards.clone(), launcher.clone());
            Rc::new(move |shown: &Envelope| {
                let agent = launcher.agents.borrow().last().cloned();
                cards.borrow_mut().note(shown, agent);
                sink(shown);
            })
        };
        let adapter: Box<dyn Adapter> = if is_codex(&launcher.steps) {
            Box::new(agent_core::codex::CodexAdapter::new())
        } else {
            Box::new(agent_core::claude::ClaudeAdapter::new())
        };
        let session = ChatSession::build_with(
            adapter,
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
                checker: launcher.clone(),
            },
        );
        Self {
            ctx,
            recording,
            launcher,
            store,
            thread,
            answered: Cell::new(None),
            sent: RefCell::default(),
            helped: Cell::new(0),
            broken: RefCell::default(),
            cards,
            replies: Rc::default(),
            clock,
            session,
            seen,
            home,
        }
    }

    /// Plays `recording` under `faults` until all is at rest, or says what kept it from that.
    pub(super) fn run(recording: &str, faults: &[Fault]) -> Result<Run, Failure> {
        let run = || {
            in_loop(|ctx| {
                let replay = Replay::with_faults(ctx, recording, faults);
                replay.live_through();
                replay.check_the_rules();
                let launches = replay.launches().len();
                let replies = replay.replies.borrow().clone();
                let agents = replay.launcher.agents.borrow().clone();
                let fired = agents.iter().flat_map(|agent| agent.fired.borrow().clone());
                Run {
                    fired: fired.collect(),
                    transcript: replay.transcript(),
                    launches,
                    took: replay.clock.now(),
                    replies,
                    broken: replay.broken.take(),
                }
            })
        };
        catch_unwind(AssertUnwindSafe(run))
            .map_err(|_| first_panic().unwrap_or_else(|| Failure::new("an unseen panic", "")))
    }

    /// Runs everything that is ready without moving the clock.
    pub(super) fn settle(&self) {
        let mut turns = 0;
        while self.ctx.iteration(false) {
            turns += 1;
            assert!(
                turns < MOST_TURNS_OF_THE_LOOP,
                "never settled: the main loop is always busy"
            );
        }
        if let Some(panic) = first_panic() {
            panic!("a task panicked: {panic}");
        }
        self.no_card_waits_for_a_dead_process();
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

    fn agent(&self) -> (usize, Rc<AgentState>) {
        let agents = self.launcher.agents.borrow();
        let agent = agents.last().expect("a started agent").clone();
        (agents.len() - 1, agent)
    }

    /// Plays on until the recorded user is due, the recording ends or nothing more happens.
    fn next_pause(&self) -> Pause {
        loop {
            self.settle();
            let (launch, agent) = self.agent();
            if let Some(fault) = agent.wants_asking.take() {
                self.ask_for_a_late_reply(agent, fault);
                continue;
            }
            let expecting = agent.expecting.borrow().clone();
            if let Some((step, frame)) = expecting.filter(|_| agent.alive.get()) {
                let shown = !is_answer(&frame) || !self.cards.borrow().open.is_empty();
                if shown && self.answered.get() != Some((launch, step)) {
                    self.answered.set(Some((launch, step)));
                    return Pause::Ask {
                        launch,
                        step,
                        frame,
                    };
                }
            }
            if agent.finished.get() {
                return Pause::Finished;
            }
            if !self.clock.end_next_wait(Duration::MAX) {
                return Pause::Silent;
            }
        }
    }

    /// Asks the agent for a task's output, which it gives after the session gave up on it.
    fn ask_for_a_late_reply(&self, agent: Rc<AgentState>, fault: Fault) {
        let FaultKind::LateReply { by_ms } = fault.kind else {
            panic!("not a late reply: {fault:?}");
        };
        let replies = self.replies.clone();
        let control = Control::TaskOutput {
            task_id: "simulated".into(),
        };
        let id = self.session.inner.control_for(
            control,
            Some(Box::new(move |reply| replies.borrow_mut().push(reply))),
        );
        let late = self.clock.wait(REPLY_WAITS + Duration::from_millis(by_ms));
        glib::spawn_future_local(async move {
            late.await;
            if agent.answers() {
                let response = json!({"subtype": "success", "request_id": id,
                    "response": {"output": "a late reply"}});
                agent.fired.borrow_mut().push(fault);
                (agent.print)(
                    &json!({"type": "control_response", "response": response}).to_string(),
                );
            }
        });
    }

    /// Plays on to the next line the recorded user sent, or returns none at the recording's end.
    pub(super) fn next_ask(&self) -> Option<Value> {
        match self.next_pause() {
            Pause::Ask { frame, .. } => Some(frame),
            Pause::Finished => None,
            Pause::Silent => panic!(
                "the agent still waits for an answer; it was sent {:?}",
                self.unexpected()
            ),
        }
    }

    /// Does through the session what the recorded user did with `ask`.
    pub(super) fn answer(&self, ask: &Value) {
        if let Some(text) = message_in(ask) {
            self.say(text);
            return;
        }
        match ask["type"].as_str() {
            None if is_answer(ask) => {
                let request = self.cards.borrow().newest.clone().expect("a shown card");
                let decision = if ask["result"]["decision"] == "accept" {
                    Decision::Allow
                } else {
                    Decision::Deny
                };
                self.session.respond_approval(&request, decision);
            }
            None if ask["method"].is_string() => {}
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
            Some("control_request") => {}
            _ => panic!("no user action stands for {ask}"),
        }
    }

    /// Sends `text` as the user, numbered so that no two messages are the same.
    pub(super) fn say(&self, text: &str) -> String {
        let number = self.sent.borrow().len() + 1;
        let text = match number {
            1 => text.to_owned(),
            _ => format!("{text} (message {number})"),
        };
        self.sent.borrow_mut().push(text.clone());
        self.session.send_prompt(&text);
        text
    }

    /// Plays the whole recording with its user's own answers.
    pub(super) fn play_to_end(&self) {
        while let Some(ask) = self.next_ask() {
            self.answer(&ask);
        }
    }

    /// Plays on with the recorded user's own answers until the agent says nothing more.
    pub(super) fn play_until_silent(&self) {
        loop {
            match self.next_pause() {
                Pause::Ask { frame, .. } => self.answer(&frame),
                Pause::Silent => return,
                Pause::Finished => panic!("the agent never fell silent"),
            }
        }
    }

    /// Prints `line` as the running agent, also when the agent is hung.
    pub(super) fn print(&self, line: &str) {
        (self.agent().1.print)(line);
        self.settle();
    }

    /// The agent's bare answer to the newest Stop it has not read, without the end of the turn.
    pub(super) fn answer_to_stop(&self) -> Value {
        let (_, agent) = self.agent();
        let unread = agent.unread.borrow();
        let stop = unread.iter().rev().find(|line| is_interrupt(line));
        reply_to(stop.expect("an unread Stop")).swap_remove(0)
    }

    /// Plays on through every fault, with a user who tries again, until all is at rest.
    fn live_through(&self) {
        let mut stopped = None;
        for _ in 0..MOST_ACTS {
            match self.next_pause() {
                Pause::Ask {
                    launch,
                    step,
                    frame,
                } => {
                    if let Some((fault, by)) = self.lateness(launch, step) {
                        self.advance(self.session.inner.approval_deadline.get() + by);
                        self.launcher.agents.borrow()[launch]
                            .fired
                            .borrow_mut()
                            .push(fault);
                    }
                    self.answer(&frame);
                }
                Pause::Finished if self.comes_to_rest() => {
                    self.no_card_is_open_at_rest();
                    return;
                }
                Pause::Finished | Pause::Silent => self.try_again(&mut stopped),
            }
        }
        panic!("never settled: still at it after {MOST_ACTS} acts of the user");
    }

    /// The fault that makes the user answer late at `step` of start number `launch`, and by how long.
    fn lateness(&self, launch: usize, step: usize) -> Option<(Fault, Duration)> {
        self.launcher.faults.iter().find_map(|fault| {
            let here = fault.launch == launch && fault.step == step;
            match fault.kind {
                FaultKind::LateAnswer { by_ms } if here => {
                    Some((fault.clone(), Duration::from_millis(by_ms)))
                }
                _ => None,
            }
        })
    }

    /// Lets every wait end, and returns whether the session then has nothing open.
    fn comes_to_rest(&self) -> bool {
        while self.clock.end_next_wait(Duration::MAX) {
            self.settle();
        }
        let inner = &self.session.inner;
        let open = inner.adapter.borrow().pending_request_ids();
        !inner.state.borrow().running_turn && inner.starting.borrow().is_none() && open.is_empty()
    }

    /// Does what a user does with an agent that is gone or silent: send again, stop, then end it.
    fn try_again(&self, stopped: &mut Option<usize>) {
        self.helped.set(self.helped.get() + 1);
        self.a_deaf_agent_is_noticed();
        self.a_stuck_session_has_a_cause();
        let (launch, agent) = self.agent();
        let status = self.session.status();
        if !status.alive {
            let mut recorded = self.launcher.steps.iter().map(Step::frame);
            let prompt = recorded.find_map(message_in);
            self.say(prompt.expect("a recorded prompt"));
        } else if status.running_turn && *stopped != Some(launch) {
            *stopped = Some(launch);
            self.session.interrupt();
        } else if status.running_turn && !agent.answers() {
            self.an_unanswered_stop_can_be_ended();
        } else {
            if status.running_turn {
                let goes_on = "the turn goes on with an agent that answers";
                self.broke("Stop does nothing", goes_on);
            }
            self.session.reload_session();
        }
    }

    /// Every line the session wrote that the recording has no place for.
    pub(super) fn unexpected(&self) -> Vec<Value> {
        let agents = self.launcher.agents.borrow();
        agents
            .iter()
            .flat_map(|agent| {
                let mut lines = agent.unexpected.borrow().clone();
                lines.extend(agent.unread.borrow().iter().cloned());
                lines
            })
            .collect()
    }

    /// What each agent was started with.
    pub(super) fn launches(&self) -> Vec<SpawnSpec> {
        self.launcher.launches.borrow().clone()
    }

    pub(super) fn stored(&self) -> Vec<(i64, Envelope)> {
        self.store
            .events(&self.thread, None, 10_000)
            .expect("the stored events")
    }

    /// Everything shown and stored, with the ids the app made up numbered in order.
    pub(super) fn transcript(&self) -> String {
        let stored = self.stored();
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
