use agent_core::adapter::{Control, Driver, Mode};
use agent_core::event::{Decision, Envelope};

pub mod session;
pub mod view;
pub mod workspace_files;

pub const SWITCH_CONTINUATION: &str = "Continue the unfinished task after the model switch. \
    Review the existing context and current workspace state, then proceed from where the \
    interrupted turn left off. Do not repeat completed actions. Any unanswered approval or \
    question was cancelled by the switch; ask again if it is still needed.";

/// One image staged with a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptImage {
    pub meta: agent_core::attachment::AttachmentRef,
    pub path: String,
    pub data_base64: std::rc::Rc<str>,
}

/// What the user sends, and whether they typed the `! ` that lets it run in bash at the keyboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptInput {
    pub text: String,
    pub images: Vec<PromptImage>,
    pub typed: bool,
    pub may_run: bool,
}

impl PromptInput {
    /// Creates an input of text alone.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
            typed: false,
            may_run: false,
        }
    }

    /// Creates an input of text the user just sent from the composer.
    pub fn typed(text: impl Into<String>) -> Self {
        Self {
            typed: true,
            ..Self::text(text)
        }
    }

    /// The images' refs, what the transcript and the store keep.
    pub fn refs(&self) -> Vec<agent_core::attachment::AttachmentRef> {
        self.images.iter().map(|i| i.meta.clone()).collect()
    }

    /// The images as the adapter takes them.
    pub fn wire(&self) -> Vec<agent_core::attachment::PromptAttachment> {
        self.images
            .iter()
            .map(|i| agent_core::attachment::PromptAttachment {
                meta: i.meta.clone(),
                path: i.path.clone(),
                data_base64: i.data_base64.to_string(),
            })
            .collect()
    }

    /// The text with a placeholder per image.
    pub fn text_with_placeholders(&self) -> String {
        agent_core::attachment::text_with_placeholders(&self.text, &self.refs())
    }
}

/// Takes a control's answer, or why there is none.
pub type ControlReply = std::boxed::Box<dyn FnOnce(Result<serde_json::Value, String>)>;

/// What the view can ask of a thread.
pub trait ChatBackend {
    /// The agent's driver alone, for what runs on every streamed delta.
    fn driver(&self) -> Driver {
        self.status().driver
    }
    /// Current canonical scope, including a queued worker before its first process event.
    fn worker_scope(
        &self,
        _worker: &agent_core::delegation::WorkerId,
    ) -> Option<agent_core::delegation::scope::Scope> {
        None
    }
    /// An operator action on a supervised worker.
    fn worker_action(&self, _action: WorkerAction) -> bool {
        false
    }
    /// The generation of `worker`'s process while one is up.
    fn worker_process(
        &self,
        _worker: &agent_core::delegation::WorkerId,
    ) -> Option<agent_core::delegation::ProcessGeneration> {
        None
    }
    /// Reads the end of background task `task`'s output from `worker`'s own process.
    fn worker_task_output(
        &self,
        _worker: &agent_core::delegation::WorkerId,
        _generation: agent_core::delegation::ProcessGeneration,
        _task: &str,
        _reply: ControlReply,
    ) -> bool {
        false
    }
    /// The stored events of one run of a delegated worker, read off the main thread.
    fn worker_history(&self, _scope: &agent_core::delegation::scope::Scope) -> Option<RunRead> {
        None
    }
    /// The child's own workspace and turn baseline.
    fn worker_diff_source(
        &self,
        _scope: &agent_core::delegation::scope::Scope,
    ) -> Option<std::rc::Rc<dyn DiffSource>> {
        None
    }
    fn send_prompt(&self, text: &str);
    /// Why a prompt sent now would go nowhere.
    fn send_refusal(&self) -> Option<String> {
        None
    }
    fn queue_prompt(&self, text: &str) {
        self.send_prompt(text);
    }
    /// A message written while a turn runs, for an agent that takes it at once.
    fn steer_prompt(&self, text: &str) {
        self.queue_prompt(text);
    }
    /// Sends a prompt with images.
    fn send_input(&self, input: &PromptInput) {
        if input.images.is_empty() {
            self.send_prompt(&input.text);
        }
    }
    /// Queues a prompt with images.
    fn queue_input(&self, input: &PromptInput) {
        if input.images.is_empty() {
            self.queue_prompt(&input.text);
        }
    }
    /// Steers the running turn with images.
    fn steer_input(&self, input: &PromptInput) {
        if input.images.is_empty() {
            self.steer_prompt(&input.text);
        }
    }
    /// Runs a command the user typed in the thread's folder, or says why not.
    fn run_shell_line(&self, _command: &str) -> Result<(), String> {
        Err("Commands cannot be run in this thread.".to_owned())
    }
    /// Stops a running shell line and all it started.
    fn stop_shell_line(&self, _item: &str) {}
    fn interrupt(&self);
    /// Ends the agent process that did not answer a Stop.
    fn end_unanswered(&self) {}
    fn respond_approval(&self, request: &str, decision: Decision);
    fn respond_approval_with_rule(
        &self,
        request: &str,
        decision: Decision,
        custom_rule: Option<crate::always_allow::Rule>,
    ) {
        let _ = custom_rule;
        self.respond_approval(request, decision);
    }
    fn answer_questions(
        &self,
        request: &str,
        answers: serde_json::Value,
        annotations: Option<serde_json::Value>,
    );
    /// Answers a form.
    fn respond_form(
        &self,
        request: &str,
        action: agent_core::form::FormAction,
        content: Option<serde_json::Value>,
    ) -> bool {
        let _ = (request, action, content);
        false
    }
    /// Switches the model, the agent or both.
    fn switch(&self, driver: Driver, model: Option<String>, effort: Option<String>);
    /// Switches onto a profile of `driver`.
    fn switch_profile(
        &self,
        driver: Driver,
        profile: String,
        model: Option<String>,
        effort: Option<String>,
    ) {
        let _ = profile;
        self.switch(driver, model, effort);
    }
    /// What switching to `to` would cost, one sentence each.
    fn switch_caveats(&self, _to: Driver) -> Vec<String> {
        Vec::new()
    }
    /// Restarts the agent process while keeping this thread's provider conversation.
    fn reload_session(&self);
    fn set_mode(&self, mode: Mode);
    /// Returns the request id the `ControlResult` will carry.
    fn control(&self, control: Control) -> String;
    /// Current agent, model, mode and capabilities for the header and typeahead.
    fn status(&self) -> SessionStatus;
    /// Where the agent process is in its life, for the header.
    fn lifecycle(&self) -> Lifecycle {
        Lifecycle::default()
    }
    /// What the running agent process was launched on beyond its agent and model.
    fn launch_source(&self) -> Option<String> {
        None
    }
    /// Pops the most recent queued user prompt if sitting in queue, returning.
    fn pop_queued_prompt(&self) -> Option<(String, String)> {
        None
    }
    /// Pops the newest queued prompt with its images.
    fn pop_queued_input(&self) -> Option<(String, PromptInput)> {
        self.pop_queued_prompt()
            .map(|(item, text)| (item, PromptInput::text(text)))
    }
}

/// Told each new [`Lifecycle`] of a session.
pub type LifecycleListener = std::rc::Rc<dyn Fn(Lifecycle)>;

/// Where a thread's agent process is in its life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Lifecycle {
    pub alive: bool,
    pub starting: bool,
    pub stop_asked: Option<std::time::Instant>,
}

/// Actions originating in a supervised worker inspector.
pub enum WorkerAction {
    Send {
        scope: agent_core::delegation::scope::Scope,
        text: String,
    },
    Cancel {
        scope: agent_core::delegation::scope::Scope,
    },
    Close {
        scope: agent_core::delegation::scope::Scope,
    },
    Approve {
        scope: agent_core::delegation::scope::Scope,
        request: String,
        decision: Decision,
        custom_rule: Option<crate::always_allow::Rule>,
    },
    Answer {
        scope: agent_core::delegation::scope::Scope,
        request: String,
        answers: serde_json::Value,
        annotations: Option<serde_json::Value>,
    },
    Form {
        scope: agent_core::delegation::scope::Scope,
        request: String,
        action: agent_core::form::FormAction,
        content: Option<serde_json::Value>,
    },
}

/// Where the model picker gets its rows.
pub trait ModelSource {
    /// Returns the current model snapshot.
    fn models(&self) -> Vec<agent_core::catalog::CatalogModel>;
    /// Returns the picker's groups.
    fn groups(&self) -> Option<Vec<agent_core::catalog::SourceGroup>> {
        None
    }
    /// The name of the model server the thread runs on now, for the header.
    fn current_server(&self) -> Option<String> {
        None
    }
    /// Calls `f` on the main thread each time the snapshot changes.
    fn connect_changed(&self, f: Box<dyn Fn()>) -> u64;
    /// Removes a listener added by [`Self::connect_changed`].
    fn disconnect(&self, id: u64);
    /// How old the shown lists are and whether a fetch is running, for the picker's footer.
    fn status(&self) -> Option<crate::freshness::CatalogStatus> {
        None
    }
    /// Refreshes the model lists when the picker opens.
    fn refresh_lists(self: std::rc::Rc<Self>, _force: bool) {}
    /// Calls `f` when [`Self::status`] may have changed.
    fn connect_status_changed(&self, _f: Box<dyn Fn()>) -> Option<u64> {
        None
    }
    /// Removes a listener added by [`Self::connect_status_changed`].
    fn disconnect_status(&self, _id: u64) {}
}

/// What a file-change card asks about.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffAsk {
    pub item: String,
    pub input: serde_json::Value,
}

/// A card's diff, or why there is none.
pub type DiffReply = Result<agent_kit::filediff::Shown, String>;

/// Where a file-change card gets its diff and opens it in the external tool.
pub trait DiffSource {
    /// Computes the diff off the main thread.
    fn load(&self, ask: DiffAsk, done: Box<dyn FnOnce(DiffReply)>);
    /// Opens the item's file in the configured external tool.
    fn open_external(&self, ask: DiffAsk);
    /// Opens the item's file in the configured editor at its first changed line.
    fn open_in_editor(&self, ask: DiffAsk, parent: gtk4::Widget);
    /// Opens a file a card or a reply's link named in the editor at its line.
    fn open_location(&self, location: agent_kit::editor::Location, parent: gtk4::Widget);
}

/// Where a thread's composer gets the user's saved prompts and what its `{file}`.
pub trait PromptSource {
    /// The saved prompts offered in a thread in `dir`.
    fn saved_prompts(
        &self,
        dir: Option<&std::path::Path>,
    ) -> Vec<agent_core::saved_prompts::SavedPrompt>;
    /// The file in focus in the thread's diff panel.
    fn focused_file(&self) -> Option<String>;
}

/// The answer to reading a thread's images.
pub type ImagesRead = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<agent_kit::store::StoredImage>, String>>>,
>;

/// The answer to reading dismissed images.
pub type DismissedRead =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<String>, String>>>>;

/// The answer to reading events around an image.
pub type AroundRead = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<agent_kit::store::StoredEvent>, String>>>,
>;

/// The answer to reading a worker run's events.
pub type RunRead = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<agent_core::event::Envelope>, String>>>,
>;

/// Where a thread's view reads every image of the thread and its workers.
pub trait ImageSource {
    /// Reads them off the main thread, after the writes queued so far.
    fn read(&self) -> ImagesRead;
    /// Reads which images the user took off the thread's page, off the main thread.
    fn dismissed(&self) -> DismissedRead {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Saves the whole set of dismissed images.
    fn set_dismissed(&self, _keys: Vec<String>) {}
    /// Reads the stored conversation around one.
    fn around(
        &self,
        place: &agent_kit::store::ImagePlace,
        run: Option<&agent_kit::store::ImageRun>,
    ) -> AroundRead;
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionStatus {
    pub driver: Driver,
    pub model: Option<String>,
    pub pending_model: Option<String>,
    pub effort: Option<String>,
    pub mode: Mode,
    pub running_turn: bool,
    pub alive: bool,
    pub capabilities: agent_core::caps::Capabilities,
    pub commands: std::rc::Rc<[agent_core::event::AgentCommand]>,
    pub images_refused: Option<&'static str>,
    pub remote: bool,
}

/// Where a backend delivers envelopes.
pub type EnvelopeSink = std::rc::Rc<dyn Fn(&Envelope)>;
