//! The chat thread widget: transcript, composer with typeahead, approvals and panels.
//!
//! [`ChatView`] renders one thread from canonical [`Envelope`]s (fed through [`ChatView::sink`])
//! and calls [`ChatBackend`] for every user action. It never touches a process, the store or
//! an adapter.
//!
//! Structure:
//! - `model`: the pure envelope → item reducer (expand state, approvals, gauge, plan);
//! - `markdown`: pure markdown → Pango-markup/code blocks;
//! - `typeahead`, `payload`: pure key handling, completion and control-payload readers;
//! - `transcript`, `cards`, `composer`, `header`, `panels`: the widgets;
//! - `demo`: a scripted fake backend for `--chat-demo`.
//!
//! Re-entrancy rule: a backend may call the sink synchronously from inside any trait method,
//! so no `RefCell` borrow is ever held across a backend call.

mod activity_map;
mod activity_panel;
mod activity_summary;
mod background;
mod beside;
mod card_canvas;
mod cards;
mod composer;
mod context_offer;
mod delegation;
pub mod demo;
mod difftext;
mod follow;
mod form_card;
mod form_draft;
mod git_card;
mod header;
mod image_dismissal;
mod image_gallery;
mod images;
mod interruption;
mod map_cards;
pub(crate) mod markdown;
pub mod model;
mod panels;
mod payload;
pub(crate) mod permission;
mod quick_replies;
mod shelf;
mod subagents;
mod thinking;
mod thread_images;
mod transcript;
mod tray;
mod typeahead;
pub mod usage;

pub(crate) use cards::guard_links;

#[cfg(test)]
mod gap_tests;
#[cfg(test)]
mod resize_tests;
#[cfg(test)]
mod ux_tests;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};

use adw::subclass::prelude::*;
use agent_core::adapter::{Control, Driver, Mode};
use agent_core::commands::{builtins, compact_text, BuiltinAction, Trigger};
use agent_core::context_meter::{ContextState, ContextWarning, MeterAction, WarnLatch};
use agent_core::event::Event;
use agent_core::event::{BackgroundTask, BackgroundTaskKind, Envelope, PlanStep, StepStatus};
use agent_core::saved_prompts;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use super::workspace_files;
use super::{
    ChatBackend, DiffAsk, DiffSource, EnvelopeSink, ModelSource, PromptSource, SessionStatus,
};
use crate::account_status::AccountStatus;
use cards::{RowEvent, RowSink};
use composer::{Composer, ComposerHost};
use header::{Header, MODES};
use model::{Change, Tone, Transcript};
use panels::{ModelListener, PanelCtx, Requests};
use transcript::TranscriptView;
use usage::UsageIndicator;

/// Something the view cannot do itself; the window (wave 3) connects to these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewAction {
    /// `/clear`, `/new`.
    NewThread,
    /// A turn's changes row: show this thread's Changes panel.
    ShowChanges,
    /// `/images`: every image of the thread and its sub-agents.
    ShowImages,
    /// The transcript went to a place the user asked for: what covers it gives way.
    ConversationShown,
    /// `/handoff [agent]`.
    Handoff { target: Option<Driver> },
    /// `/fork`.
    Fork,
    /// `/fork worktree`: a fork in a new worktree of its own (asked first).
    ForkInWorktree,
    /// `/compare`: this thread beside a fork of it (or its source).
    CompareForks,
    /// `/ask`: ask several agents at once in parallel forks.
    AskSeveral(Option<String>),
    /// `/rewind`.
    Rewind,
    /// `/compact` on an agent with no compaction command: continue in a fresh thread of the same
    /// agent through a budgeted handoff ("handoff-to-self").
    CompactByHandoff,
    /// The user picked `mode` in the header for this thread's `driver`: the window offers to make
    /// it that agent's default for new threads.
    ModeChosen { driver: Driver, mode: Mode },
    /// "Don't suggest these" on the quick-reply chips: the window turns the setting off, which
    /// applies at once, and says where it turns back on.
    StopQuickReplies,
    /// A comment written on one of this thread's file-change cards: the window adds it to the
    /// thread's review, the one its diff panel's "Send Review" sends.
    ReviewComment(CardComment),
    /// Opens the merge preview for a delegated child's isolated worktree branch.
    MergeWorker(String),
    /// Opens the schedule dialog seeded with an optional draft/command argument.
    Schedule {
        initial: Option<String>,
        has_images: bool,
        clear_composer: bool,
    },
}

/// A comment written on a file-change card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardComment {
    /// The repository root (canonical) the card's diff names its files from.
    pub root: std::path::PathBuf,
    /// The file, as the card's diff names it from `root`, and the lines chosen.
    pub place: agent_kit::diff::CardSpan,
    /// What the user wrote.
    pub note: String,
}

/// What a gauge popover action runs: a built-in command, or something for the window.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MeterDispatch {
    Builtin(BuiltinAction),
    View(ViewAction),
}

/// Compact is the `/compact` built-in (the agent's own command, else the hand-off notice and
/// fork); Continue is the hand-off fork itself; the breakdown is `/context`.
fn meter_dispatch(action: MeterAction) -> MeterDispatch {
    match action {
        MeterAction::Compact => MeterDispatch::Builtin(BuiltinAction::Compact),
        MeterAction::Continue => MeterDispatch::View(ViewAction::CompactByHandoff),
        MeterAction::Breakdown => MeterDispatch::Builtin(BuiltinAction::OpenContext),
    }
}

type ActionHandler = Rc<dyn Fn(&ViewAction)>;
type ScheduleActionHandler = Rc<dyn Fn(&str)>;

const STYLE: &str = include_str!("view/style.css");

fn mode_change_asks_first(status: &SessionStatus, mode: Mode) -> bool {
    status.running_turn
        && status.capabilities.mode_change_restarts
        && !status.capabilities.live_approvals
        && mode != status.mode
        && matches!(mode, Mode::Plan | Mode::AcceptEdits)
}

thread_local! {
    static STYLE_LOADED: Cell<bool> = const { Cell::new(false) };
}

/// Loads the embedded style sheet once per process (above the app's brand CSS).
fn load_style() {
    crate::style::install_once(&STYLE_LOADED, STYLE);
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ChatView {
        pub(super) inner: RefCell<Option<Rc<Inner>>>,
        pub(super) toasts: RefCell<Option<adw::ToastOverlay>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ChatView {
        const NAME: &'static str = "AgentTerminalChatView";
        type Type = super::ChatView;
        type ParentType = gtk4::Box;
    }

    impl ObjectImpl for ChatView {
        fn dispose(&self) {
            if let Some(inner) = self.inner.borrow_mut().take() {
                inner.composer.dispose();
                inner.disconnect_models();
            }
        }
    }
    impl WidgetImpl for ChatView {}
    impl BoxImpl for ChatView {}
}

glib::wrapper! {
    pub struct ChatView(ObjectSubclass<imp::ChatView>)
        @extends gtk4::Box, gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Orientable;
}

/// A thread's stored history reduced to what its view holds. It touches no widget, so a long
/// history is reduced off the main thread and only shown on it ([`ChatView::show_replayed`]).
pub struct Replayed {
    model: Transcript,
    activity: agent_core::activity::Activity,
    count: usize,
}

impl Replayed {
    /// Reduces `envs`, each with the agent that produced it (`None`: `current`), for a view
    /// whose agent process is up (`alive`) or is not.
    pub fn reduce(envs: &[(Option<Driver>, Envelope)], current: Driver, alive: bool) -> Self {
        let mut model = Transcript::new();
        let mut activity = agent_core::activity::Activity::default();
        let history = envs.iter().map(|(d, e)| (*d, e));
        reduce_history(&mut model, &mut activity, history, current, alive);
        Self {
            model,
            activity,
            count: envs.len(),
        }
    }
}

fn reduce_history<'a>(
    model: &mut Transcript,
    activity: &mut agent_core::activity::Activity,
    envs: impl Iterator<Item = (Option<Driver>, &'a Envelope)>,
    current: Driver,
    alive: bool,
) {
    for (driver, env) in envs {
        model.apply(env, driver.unwrap_or(current));
        // Stored history has no times the view saw: its steps are placed by order.
        activity.apply_root(env, None);
    }
    // With no live agent behind the view (it is built before its session starts), what the
    // history left open can never finish: settle it now, before any row is built. A session
    // that starts (and resumes) afterwards emits fresh events of its own.
    if !alive && model.settle_stale() {
        tracing::info!("chat view: settled a stored turn left open");
    }
    // Reasoning loaded from the store says so.
    model.mark_replayed();
}

/// The view's state. Held strongly only by the widget; every handler holds a `Weak`.
pub(crate) struct Inner {
    backend: Rc<dyn ChatBackend>,
    model: Rc<RefCell<Transcript>>,
    transcript: Rc<TranscriptView>,
    composer: Rc<Composer>,
    compare_strip: gtk4::Box,
    header: Header,
    schedule_status: gtk4::Box,
    schedule_status_label: gtk4::Label,
    schedule_status_paused: Cell<Option<bool>>,
    schedule_status_action: RefCell<Option<ScheduleActionHandler>>,
    plan: PlanPanel,
    interruption: interruption::InterruptionShelf,
    /// The worker run shown on the shelf; `None` means the root transcript.
    interruption_scope: RefCell<Option<agent_core::delegation::scope::Scope>>,
    /// Worker approvals dangerous permissive mode already answered, while they still wait.
    worker_auto_allowed:
        RefCell<std::collections::HashSet<(agent_core::delegation::scope::Scope, String)>>,
    /// The bouncing dots above the composer while the agent works.
    thinking: thinking::ThinkingStrip,
    /// The offer to compact or continue, above the composer, when the context runs low.
    context_offer: context_offer::ContextOffer,
    /// When the offer is made (Settings → General → Threads), set by the window.
    context_warning: Cell<ContextWarning>,
    /// Whether this crossing of the warning point was already offered. In memory only.
    warn_latch: Cell<WarnLatch>,
    /// Where the agent process ran when it last started ([`ChatBackend::launch_source`]);
    /// `None` before the first live start.
    shown_source: RefCell<Option<Option<String>>>,
    /// What the header's agent chip was last drawn from: redrawn only on a change.
    shown_chip: RefCell<Option<AgentChip>>,
    requests: Rc<Requests>,
    /// Both agents' model lists for the picker (`None`: the backend's `ListModels`).
    models: RefCell<Option<Rc<dyn ModelSource>>>,
    /// The id of the view's listener on `models`, removed when the view goes away.
    model_conn: Cell<Option<u64>>,
    /// Account and plan usage: fed by this thread's `QuotaUpdated` events, shown in the header.
    account: RefCell<Option<Rc<AccountStatus>>>,
    usage: RefCell<Option<Rc<UsageIndicator>>>,
    /// The open model picker's refresh hook (see [`PanelCtx::model_listener`]).
    model_listener: ModelListener,
    actions: RefCell<Vec<ActionHandler>>,
    /// Where file-change cards get their diff and open it in the external tool.
    diffs: RefCell<Option<Rc<dyn DiffSource>>>,
    /// The user's saved prompts and the diff panel's focused file (the `/` typeahead).
    prompts: RefCell<Option<Rc<dyn PromptSource>>>,
    /// Items changed since the last flush (streaming deltas are coalesced per frame).
    dirty: RefCell<Vec<String>>,
    flush_queued: Cell<bool>,
    widget: glib::WeakRef<ChatView>,
    /// Where every card's events go (the transcript's and the sub-agent panel's).
    row_sink: RowSink,
    /// The header's list of the thread's sub-agents.
    subagent_button: Rc<subagents::SubagentButton>,
    /// The sticky card above the composer listing the sub-agents still at work.
    activity_panel: Rc<activity_panel::ActivityPanel>,
    /// The sub-agent shown on its own, while its dialog is open.
    subagent_panel: RefCell<Option<Rc<subagents::SubagentPanel>>>,
    /// Sub-agent items (and their steps) changed since the last flush.
    subagent_changes: RefCell<Vec<String>>,
    delegation: RefCell<delegation::Workers>,
    worker_inspector: RefCell<Option<Rc<delegation::Inspector>>>,
    /// A sub-agent to open in the inspector once the registry lists it.
    pending_inspect: RefCell<Option<String>>,
    worker_flush_queued: Cell<bool>,
    /// The background shell task whose output is shown, while its dialog is open.
    task_panel: RefCell<Option<Rc<background::TaskOutputPanel>>>,
    /// The thread's folder: what the app's own `@` file index lists for agents that do not
    /// answer `Control::FileSuggestions` themselves.
    workspace: RefCell<Option<std::path::PathBuf>>,
    file_seq: Cell<u64>,
    /// The folder's file list, reused for a few seconds between keystrokes.
    file_index: RefCell<workspace_files::Index>,
    /// The agent process's [`crate::chat::Lifecycle`] as the header last showed it: an envelope
    /// that moves it (the agent answering, exiting) refreshes the header.
    shown_lifecycle: Cell<crate::chat::Lifecycle>,
    /// What the thread and its branches did, folded for the Map and the Activity tab.
    activity: Rc<RefCell<agent_core::activity::Activity>>,
    /// The Map, beside the conversation in `views`.
    map: Rc<activity_map::ActivityMap>,
    /// The conversation and the Map: one shown at a time.
    views: gtk4::Stack,
    /// The header's Conversation / Map switch.
    show_conversation: gtk4::ToggleButton,
    show_map: gtk4::ToggleButton,
    /// "N need you": requests waiting on the user, the Map's included.
    needs_button: gtk4::Button,
    activity_queued: Cell<bool>,
    /// Listeners told when the fold moved (the Activity tab).
    activity_listeners: RefCell<Vec<Rc<dyn Fn()>>>,
    /// The Activity tab's summary, once the window asked for it.
    summary: RefCell<Option<Rc<activity_summary::ActivitySummary>>>,
    /// Every image of the thread and its workers, and the galleries showing them.
    images: thread_images::ThreadImages,
}

impl Inner {
    /// The saved prompts offered in this thread, in typeahead order.
    fn saved_prompts(&self) -> Vec<agent_core::saved_prompts::SavedPrompt> {
        let source = self.prompts.borrow().clone();
        let dir = self.workspace.borrow().clone();
        source.map_or_else(Vec::new, |s| s.saved_prompts(dir.as_deref()))
    }

    /// The gauge's reading judged against the warning setting.
    fn meter_of(
        &self,
        gauge: Option<&model::Gauge>,
    ) -> Option<agent_core::context_meter::ContextMeter> {
        gauge.map(|g| g.meter().with_warning(self.context_warning.get()))
    }

    /// A new live reading: offers to compact the first time it passes the warning point (once
    /// per crossing), keeps a shown offer's figures current, and takes the offer down once the
    /// reading is back under the point or the gauge is cleared. A reading with no window leaves
    /// it as it is.
    fn offer_if_low(&self, gauge: Option<&model::Gauge>) {
        let meter = self.meter_of(gauge);
        let mut latch = self.warn_latch.get();
        let offer = latch.observe(meter.as_ref());
        self.warn_latch.set(latch);
        match meter.as_ref().and_then(|m| m.offer_text()) {
            Some(text) if offer => {
                tracing::info!("chat view: context running low, offering to compact");
                self.context_offer.show(&text);
            }
            Some(text) => self.context_offer.refresh(&text),
            None if meter.is_some_and(|m| m.state() == ContextState::Unknown) => {}
            None => self.context_offer.hide(),
        }
    }

    /// The warning setting changed: the bar is drawn against it at once, and the crossing is
    /// judged again without offering (a lower point never pops an offer by itself).
    fn apply_context_warning(&self, warning: ContextWarning) {
        self.context_warning.set(warning);
        let gauge = self.model.borrow().gauge;
        self.header.set_warning(warning, gauge.as_ref());
        let meter = self.meter_of(gauge.as_ref());
        let mut latch = self.warn_latch.get();
        latch.prime(meter.as_ref());
        self.warn_latch.set(latch);
        match meter.as_ref().and_then(|m| m.offer_text()) {
            Some(text) if warning.enabled() => self.context_offer.refresh(&text),
            _ => self.context_offer.hide(),
        }
    }

    /// Runs what the gauge's popover or the low-context offer picked. Compact and Continue wait
    /// for the turn to end (both are off while one runs, and one can have started since they
    /// were drawn); the breakdown only reads.
    fn run_meter_action(self: &Rc<Self>, action: MeterAction) {
        let status = self.backend.status();
        let busy = status.running_turn || self.model.borrow().running;
        match meter_dispatch(action) {
            MeterDispatch::Builtin(BuiltinAction::OpenContext) => {
                self.run_action(BuiltinAction::OpenContext, "")
            }
            _ if busy => {}
            MeterDispatch::Builtin(b) => self.run_action(b, ""),
            MeterDispatch::View(v) => self.emit(v),
        }
    }
}

/// The text selected in the transcript under `root`: the first selectable label or text view
/// (a code block) holding a selection. An in-memory read of the rows on show.
fn transcript_selection(root: &gtk4::Widget) -> Option<String> {
    if let Some(label) = root.downcast_ref::<gtk4::Label>() {
        if label.is_selectable() {
            if let Some((a, b)) = label.selection_bounds() {
                let (start, end) = (a.min(b), a.max(b));
                let picked: String = label
                    .text()
                    .chars()
                    .skip(usize::try_from(start).unwrap_or(0))
                    .take(usize::try_from(end - start).unwrap_or(0))
                    .collect();
                if !picked.trim().is_empty() {
                    return Some(picked);
                }
            }
        }
    }
    if let Some(view) = root.downcast_ref::<gtk4::TextView>() {
        if let Some((start, end)) = view.buffer().selection_bounds() {
            let picked = view.buffer().text(&start, &end, false).to_string();
            if !picked.trim().is_empty() {
                return Some(picked);
            }
        }
    }
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Some(found) = transcript_selection(&widget) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

/// A callback that runs `f` on the view's state while the view lives. It holds the state weakly,
/// so a widget's handler never keeps the view alive.
fn on_inner<A>(weak: &Weak<Inner>, f: impl Fn(&Rc<Inner>, A) + 'static) -> impl Fn(A) + 'static {
    let weak = weak.clone();
    move |arg| {
        if let Some(inner) = weak.upgrade() {
            f(&inner, arg);
        }
    }
}

/// [`on_inner`] for a callback given a reference.
fn on_inner_ref<T: ?Sized + 'static>(
    weak: &Weak<Inner>,
    f: impl Fn(&Rc<Inner>, &T) + 'static,
) -> impl Fn(&T) + 'static {
    let weak = weak.clone();
    move |arg| {
        if let Some(inner) = weak.upgrade() {
            f(&inner, arg);
        }
    }
}

impl ChatView {
    pub fn new(backend: Rc<dyn ChatBackend>) -> Self {
        load_style();
        let view: Self = glib::Object::builder()
            .property("orientation", gtk4::Orientation::Vertical)
            .build();
        view.add_css_class("chat-view");

        let inner = Rc::new_cyclic(|weak: &Weak<Inner>| {
            let sink: RowSink = Rc::new(on_inner(weak, |inner, e| inner.row_event(e)));
            let activity = Rc::new(RefCell::new(agent_core::activity::Activity::new()));
            let subagent_button =
                subagents::SubagentButton::new(on_inner_ref(weak, |inner, id: &str| {
                    inner.open_subagent(id)
                }));
            let w = weak.clone();
            let activity_panel = activity_panel::ActivityPanel::new(
                on_inner_ref(weak, |inner, key: &activity_panel::Key| {
                    inner.open_card(key)
                }),
                move || {
                    if let Some(inner) = w.upgrade() {
                        inner.refresh_subagents(&[]);
                    }
                },
            );
            let interruption = interruption::InterruptionShelf::new(
                Rc::new(on_inner(weak, |inner, event| inner.interruption_row(event))),
                on_inner(weak, |inner, id: String| {
                    inner.jump_interruption(&id);
                }),
            );
            Inner {
                backend,
                model: Rc::new(RefCell::new(Transcript::new())),
                transcript: TranscriptView::new(sink.clone()),
                composer: Composer::new(),
                compare_strip: gtk4::Box::new(gtk4::Orientation::Vertical, 6),
                header: Header::new(),
                schedule_status: gtk4::Box::new(gtk4::Orientation::Horizontal, 6),
                schedule_status_label: gtk4::Label::builder()
                    .wrap(true)
                    .xalign(0.0)
                    .hexpand(true)
                    .build(),
                schedule_status_paused: Cell::new(None),
                schedule_status_action: RefCell::new(None),
                plan: PlanPanel::new(),
                interruption,
                interruption_scope: RefCell::new(None),
                worker_auto_allowed: RefCell::default(),
                thinking: thinking::ThinkingStrip::new(),
                context_offer: context_offer::ContextOffer::new(),
                context_warning: Cell::new(ContextWarning::default()),
                warn_latch: Cell::new(WarnLatch::default()),
                shown_source: RefCell::new(None),
                shown_chip: RefCell::new(None),
                requests: Rc::new(Requests::default()),
                models: RefCell::new(None),
                model_conn: Cell::new(None),
                account: RefCell::new(None),
                usage: RefCell::new(None),
                model_listener: ModelListener::default(),
                actions: RefCell::new(Vec::new()),
                diffs: RefCell::new(None),
                prompts: RefCell::new(None),
                dirty: RefCell::new(Vec::new()),
                flush_queued: Cell::new(false),
                widget: view.downgrade(),
                row_sink: sink,
                subagent_button,
                activity_panel,
                subagent_panel: RefCell::new(None),
                subagent_changes: RefCell::new(Vec::new()),
                delegation: RefCell::new(delegation::Workers::default()),
                worker_inspector: RefCell::new(None),
                pending_inspect: RefCell::new(None),
                worker_flush_queued: Cell::new(false),
                task_panel: RefCell::new(None),
                workspace: RefCell::new(None),
                file_seq: Cell::new(0),
                file_index: RefCell::new(workspace_files::Index::default()),
                shown_lifecycle: Cell::new(crate::chat::Lifecycle::default()),
                map: activity_map::ActivityMap::new(
                    activity.clone(),
                    Rc::new(on_inner(weak, |inner, e| inner.map_event(e))),
                ),
                activity,
                views: gtk4::Stack::builder()
                    .vexpand(true)
                    .transition_type(gtk4::StackTransitionType::Crossfade)
                    .build(),
                show_conversation: gtk4::ToggleButton::builder()
                    .label("Conversation")
                    .active(true)
                    .build(),
                show_map: gtk4::ToggleButton::builder().label("Map").build(),
                needs_button: gtk4::Button::builder()
                    .visible(false)
                    .css_classes(["pill", "activity-needs"])
                    .valign(gtk4::Align::Center)
                    .build(),
                activity_queued: Cell::new(false),
                activity_listeners: RefCell::new(Vec::new()),
                summary: RefCell::new(None),
                images: thread_images::ThreadImages::default(),
            }
        });

        inner.header.set_subagents(inner.subagent_button.widget());
        view.append(&inner.header.bin);
        inner.schedule_status.set_visible(false);
        inner.schedule_status.set_margin_start(12);
        inner.schedule_status.set_margin_end(12);
        inner.schedule_status.set_margin_top(4);
        inner.schedule_status.set_margin_bottom(4);
        view.append(&inner.schedule_status);
        // Toasts cover the transcript only, never the shelves or the composer where the next
        // action is (see `ChatView::toast_overlay`).
        let toasts = adw::ToastOverlay::new();
        toasts.set_vexpand(true);
        // The conversation and the Map share the composer, the shelves and the stream: a
        // thread always opens on the conversation.
        // In a page of its own: hiding the transcript itself must never make the stack switch
        // to the Map.
        let conversation = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .build();
        inner.transcript.widget().set_vexpand(true);
        conversation.append(inner.transcript.widget());
        inner.views.add_named(&conversation, Some("conversation"));
        inner.views.add_named(&inner.map.root, Some("map"));
        inner.views.set_visible_child_name("conversation");
        toasts.set_child(Some(&inner.views));
        inner.connect_view_switch();
        view.append(&toasts);
        *view.imp().toasts.borrow_mut() = Some(toasts);
        let bottom = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        bottom.add_css_class("chat-bottom");
        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(860);
        clamp.set_tightening_threshold(640);
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        column.append(&inner.plan.revealer);
        column.append(inner.activity_panel.widget());
        column.append(&inner.interruption.revealer);
        column.append(&inner.context_offer.revealer);
        inner.compare_strip.set_visible(false);
        inner
            .compare_strip
            .set_accessible_role(gtk4::AccessibleRole::Group);
        inner
            .compare_strip
            .update_property(&[gtk4::accessible::Property::Label("Agent comparison")]);
        column.append(&inner.compare_strip);
        // Right above where the reply is typed: the one place the eye already is.
        column.append(&inner.thinking.revealer);
        column.append(inner.composer.widget());
        clamp.set_child(Some(&column));
        bottom.append(&clamp);
        view.append(&bottom);

        inner.transcript.connect_load_older(inner.model.clone());
        // The conversation takes what the rest leaves, so its height changes with the view's.
        let panel = Rc::downgrade(&inner.activity_panel);
        let of = view.downgrade();
        let conversation = inner.transcript.widget().downgrade();
        inner.transcript.connect_height(move || {
            if let (Some(panel), Some(view), Some(conversation)) =
                (panel.upgrade(), of.upgrade(), conversation.upgrade())
            {
                panel.set_room(view.height(), conversation.height());
            }
        });
        let at = Rc::downgrade(&inner);
        inner.activity_panel.set_focus_fallback(move || {
            if let Some(inner) = at.upgrade() {
                inner.composer.grab_focus();
            }
        });
        view.add_controller(image_drop_target(&inner.composer));
        let host: Rc<dyn ComposerHost> = inner.clone();
        inner.composer.set_host(Rc::downgrade(&host));
        inner.connect_header();
        inner.install_shortcuts(view.upcast_ref());
        inner.refresh_status();
        inner.transcript.reset(&inner.model.borrow());

        *view.imp().inner.borrow_mut() = Some(inner);
        view
    }

    fn inner(&self) -> Option<Rc<Inner>> {
        self.imp().inner.borrow().clone()
    }

    /// The scheduler owns the status and actions; this view only draws the supplied state.
    pub(crate) fn set_schedule_status(
        &self,
        text: Option<&str>,
        paused: bool,
        action: ScheduleActionHandler,
    ) {
        let Some(inner) = self.inner() else {
            return;
        };
        let row = &inner.schedule_status;
        *inner.schedule_status_action.borrow_mut() = Some(action);
        row.set_visible(text.is_some());
        let Some(text) = text else {
            return;
        };
        if inner.schedule_status_label.text() != text {
            inner.schedule_status_label.set_label(text);
        }
        // Refreshing the store or changing a pause reason must keep the same controls and
        // keyboard focus. Their callback reads the latest schedule action from the slot.
        if inner.schedule_status_paused.replace(Some(paused)) == Some(paused) {
            return;
        }
        while let Some(child) = row.first_child() {
            row.remove(&child);
        }
        row.append(&gtk4::Image::from_icon_name(
            "at-document-open-recent-symbolic",
        ));
        row.append(&inner.schedule_status_label);
        let labels: &[&str] = if paused {
            &["Resume", "Run Now", "Delete"]
        } else {
            &["Schedules…"]
        };
        for &title in labels {
            let button = gtk4::Button::with_label(title);
            let weak = Rc::downgrade(&inner);
            button.connect_clicked(move |_| {
                let action = weak
                    .upgrade()
                    .and_then(|inner| inner.schedule_status_action.borrow().clone());
                if let Some(action) = action {
                    action(title);
                }
            });
            row.append(&button);
        }
    }

    pub(crate) fn set_compare_strip(&self, child: Option<&gtk4::Box>) {
        let Some(inner) = self.inner() else { return };
        while let Some(old) = inner.compare_strip.first_child() {
            inner.compare_strip.remove(&old);
        }
        if let Some(child) = child {
            inner.compare_strip.append(child);
        }
        inner.compare_strip.set_visible(child.is_some());
    }

    /// The thread's regions for F6: the transcript and the message box, and the box's text
    /// field, which takes the focus.
    pub fn region_widgets(&self) -> Option<(gtk4::Widget, gtk4::Widget, gtk4::Widget)> {
        let inner = self.inner()?;
        // The Map stands in for the transcript while it is shown.
        let conversation: gtk4::Widget = if inner.map_shown() {
            inner.map.root.clone().upcast()
        } else {
            inner.transcript.widget().clone().upcast()
        };
        Some((
            conversation,
            inner.composer.widget().clone().upcast(),
            inner.composer.field(),
        ))
    }

    /// The activity panel (tests).
    #[cfg(test)]
    pub(crate) fn shelf_widget(&self) -> Option<gtk4::Widget> {
        self.inner()
            .map(|inner| inner.activity_panel.widget().clone().upcast())
    }

    /// Where this thread's toasts go: over the transcript, so one never covers the shelves or
    /// the composer.
    pub fn toast_overlay(&self) -> Option<adw::ToastOverlay> {
        self.imp().toasts.borrow().clone()
    }

    /// Applies one envelope from the backend.
    pub fn apply(&self, env: &Envelope) {
        if let Some(inner) = self.inner() {
            inner.apply(env);
        }
    }

    /// Bulk-loads stored history (thread open, restore): reduces every envelope into the model
    /// and then materialises only the newest window of rows, instead of building a widget per
    /// item. Control replies in history are dropped (nobody is waiting for them). Every envelope
    /// is credited to the thread's current agent; [`Replayed::reduce`] credits each to its own.
    pub fn replay(&self, envs: &[Envelope]) {
        self.replay_with(envs.iter().map(|e| (None, e)), envs.len());
    }

    /// [`ChatView::replay`] of stored history that names, per envelope, the agent that produced
    /// it (`None`: unknown, credited to the current agent). A thread that switched agents then
    /// shows each reply under its own agent and its "Continued in" dividers, as it did live.
    #[cfg(test)]
    pub fn replay_by_agent(&self, envs: &[(Option<Driver>, Envelope)]) {
        self.replay_with(envs.iter().map(|(d, e)| (*d, e)), envs.len());
    }

    fn replay_with<'a>(
        &self,
        envs: impl Iterator<Item = (Option<Driver>, &'a Envelope)>,
        count: usize,
    ) {
        let Some(inner) = self.inner() else {
            return;
        };
        let started = std::time::Instant::now();
        let status = inner.backend.status();
        reduce_history(
            &mut inner.model.borrow_mut(),
            &mut inner.activity.borrow_mut(),
            envs,
            status.driver,
            status.alive,
        );
        Self::show_model(&inner, count, started);
    }

    /// Shows history reduced by [`Replayed::reduce`], in place of anything the view holds.
    pub fn show_replayed(&self, replayed: Replayed) {
        let Some(inner) = self.inner() else {
            return;
        };
        let started = std::time::Instant::now();
        *inner.model.borrow_mut() = replayed.model;
        *inner.activity.borrow_mut() = replayed.activity;
        Self::show_model(&inner, replayed.count, started);
    }

    /// Draws the model a replay filled: the newest window of rows, and everything read off it.
    fn show_model(inner: &Rc<Inner>, count: usize, started: std::time::Instant) {
        inner.queue_activity();
        inner.dirty.borrow_mut().clear();
        inner.transcript.reset(&inner.model.borrow());
        let model = inner.model.borrow();
        inner.plan.set(&model.plan);
        inner.header.set_gauge(model.gauge.as_ref());
        // Reopening is not a crossing: history already past the point is taken as offered.
        let mut latch = WarnLatch::default();
        latch.prime(inner.meter_of(model.gauge.as_ref()).as_ref());
        inner.warn_latch.set(latch);
        inner.context_offer.hide();
        inner.header.set_extra_access(model.extra_access());
        inner.composer.set_history(model.user_messages());
        drop(model);
        inner.refresh_status();
        inner.refresh_subagents(&[]);
        tracing::info!(
            envelopes = count,
            ms = started.elapsed().as_millis() as u64,
            "chat view: replayed history"
        );
    }

    /// The thread's activity summary for the Changes panel's Activity page: built once, then
    /// redrawn whenever the fold moves while it is on screen.
    pub fn activity_summary(&self) -> Option<gtk4::Widget> {
        let inner = self.inner()?;
        if let Some(summary) = inner.summary.borrow().as_ref() {
            return Some(summary.root.clone().upcast());
        }
        let summary = activity_summary::ActivitySummary::new(inner.activity.clone());
        let weak = Rc::downgrade(&summary);
        inner.activity_listeners.borrow_mut().push(Rc::new(move || {
            if let Some(summary) = weak.upgrade().filter(|s| s.root.is_mapped()) {
                summary.refresh();
            }
        }));
        // Shown after the fold moved while hidden: catch up then.
        let weak = Rc::downgrade(&summary);
        summary.root.connect_map(move |_| {
            if let Some(summary) = weak.upgrade() {
                summary.refresh();
            }
        });
        summary.refresh();
        let root = summary.root.clone().upcast();
        *inner.summary.borrow_mut() = Some(summary);
        Some(root)
    }

    /// Where the backend delivers envelopes. Holds the view weakly.
    pub fn sink(&self) -> EnvelopeSink {
        let weak = self.downgrade();
        Rc::new(move |env: &Envelope| {
            if let Some(view) = weak.upgrade() {
                view.apply(env);
            }
        })
    }

    /// Called for every [`ViewAction`] (new thread, handoff, fork, rewind, compact fallback).
    pub fn connect_action(&self, f: impl Fn(&ViewAction) + 'static) {
        if let Some(inner) = self.inner() {
            inner.actions.borrow_mut().push(Rc::new(f));
        }
    }

    /// Tells the view the thread's folder, so `@` lists its files for agents that do not list
    /// them themselves (agy, Codex).
    pub fn set_workspace(&self, dir: &std::path::Path) {
        if let Some(inner) = self.inner() {
            *inner.workspace.borrow_mut() = Some(dir.to_path_buf());
        }
    }

    /// Gives the composer the user's saved prompts (listed after `/`) and the diff panel's focused
    /// file. Without one (the demo, tests) no saved prompt is offered.
    pub fn set_prompt_source(&self, source: Rc<dyn PromptSource>) {
        if let Some(inner) = self.inner() {
            *inner.prompts.borrow_mut() = Some(source);
        }
    }

    /// Gives file-change cards a source for their diffs and the external diff tool. Without one
    /// (the demo) "View diff" says there is none.
    pub fn set_diff_source(&self, source: Rc<dyn DiffSource>) {
        if let Some(inner) = self.inner() {
            *inner.diffs.borrow_mut() = Some(source);
        }
    }

    /// Feeds the model picker both agents' full model lists. Without a source the picker asks
    /// the backend (`Control::ListModels`), which lists only the current agent.
    pub fn set_model_source(&self, source: Rc<dyn ModelSource>) {
        let Some(inner) = self.inner() else { return };
        // One connection per source; the open picker (if any) is the listener. The hook is
        // cloned out of its cell first, so it may re-register or clear itself.
        let listener = inner.model_listener.clone();
        let id = source.connect_changed(Box::new(move || {
            let hook = listener.borrow().clone();
            if let Some(hook) = hook {
                hook();
            }
        }));
        // A source that was set before is let go of first.
        inner.disconnect_models();
        inner.model_conn.set(Some(id));
        *inner.models.borrow_mut() = Some(source);
        inner.shown_chip.take();
    }

    /// Shows the usage indicator in the header, filtered to the thread's current agent, and
    /// feeds `status` from this thread's `QuotaUpdated` events.
    ///
    /// Contract: Claude reports its plan windows on every turn by itself. agy reports none
    /// during a turn, so the HOST should send `Control::Usage` after each agy `TurnCompleted`
    /// (its reply becomes a `QuotaUpdated` that lands here).
    pub fn set_account_status(&self, status: Rc<AccountStatus>) {
        let Some(inner) = self.inner() else { return };
        let driver = inner.backend.status().driver;
        let indicator = UsageIndicator::new(status.clone(), Some(driver));
        indicator.connect_repainted(inner.header.refitter());
        inner.header.set_usage(indicator.widget());
        *inner.account.borrow_mut() = Some(status);
        *inner.usage.borrow_mut() = Some(indicator);
        inner.shown_chip.take();
    }

    /// Opens the model picker (what the header's agent chip does).
    pub fn open_model_picker(&self) {
        if let Some(inner) = self.inner() {
            inner.run_action(BuiltinAction::OpenModelPicker, "");
        }
    }

    pub fn focus_composer(&self) {
        if let Some(inner) = self.inner() {
            inner.composer.grab_focus();
        }
    }

    /// Appends a block of text (terminal output, a quoted diff, a saved prompt) to the draft at
    /// the cursor, a blank line apart from the text around it, and focuses the composer. The
    /// draft is never sent; the caller has already redacted what it passes.
    pub fn insert_attachment_text(&self, text: &str) {
        if let Some(inner) = self.inner() {
            inner.composer.insert_block(text);
        }
    }

    /// Sends a review from the diff panel as one message of the user's: queued behind a running
    /// turn (shown as queued, where the composer can take it back to edit), never steered into
    /// it; sent at once otherwise, which starts a stopped agent as any message does. The draft
    /// in the composer is left alone. `text` is the composed review, already redacted (the
    /// session redacts it again). `Err` says why it was not taken: empty, read as a slash
    /// command, or no session runs the thread to send or queue it (the backend's
    /// [`ChatBackend::send_refusal`]); nothing is sent then, so the caller keeps the review.
    pub fn submit_review(&self, text: &str) -> Result<(), String> {
        let Some(inner) = self.inner() else {
            return Err("the thread is not open".to_owned());
        };
        if text.trim().is_empty() || text.trim_start().starts_with('/') {
            return Err("it is not a review".to_owned());
        }
        if let Some(why) = inner.backend.send_refusal() {
            return Err(why);
        }
        let running = inner.backend.status().running_turn;
        inner.transcript.scroll_to_end();
        if running {
            inner.backend.queue_prompt(text);
        } else {
            inner.activity_panel.clear_finished();
            inner.refresh_subagents(&[]);
            inner.backend.send_prompt(text);
        }
        inner.refresh_status();
        Ok(())
    }

    /// Whether the composer holds unsent text (a thread with one is not blank).
    /// Whether this thread's agent runs on another machine: its transcript opens only the web
    /// links [`agent_core::remote::remote_link_allowed`] accepts.
    pub fn web_links_only(&self) -> bool {
        self.inner()
            .is_some_and(|inner| inner.backend.status().remote)
    }

    pub fn has_draft(&self) -> bool {
        self.inner()
            .is_some_and(|inner| !inner.composer.text().trim().is_empty())
    }

    /// Whether the view holds something a rebuild from the store would lose, or something on
    /// its way: a draft, staged images, a request to answer, a jump waiting for its row.
    pub fn holds_unsaved(&self) -> bool {
        self.inner().is_some_and(|inner| {
            !inner.composer.text().trim().is_empty()
                || inner.composer.has_images()
                || inner.transcript.jump_pending()
                || inner.model.borrow().pending_interruption().is_some()
        })
    }

    pub(crate) fn composer_schedule_draft(&self) -> (Option<String>, bool) {
        self.inner()
            .map(|inner| {
                let text = inner.composer.text();
                let draft = (!text.trim().is_empty()).then(|| text.clone());
                (draft, inner.composer.has_images())
            })
            .unwrap_or((None, false))
    }

    pub(crate) fn clear_composer_draft(&self) {
        if let Some(inner) = self.inner() {
            inner.composer.clear();
        }
    }

    /// The composer's text (tests).
    #[cfg(test)]
    pub(crate) fn draft(&self) -> String {
        self.inner()
            .map(|inner| inner.composer.text())
            .unwrap_or_default()
    }

    /// Whether the composer is its window's focus widget (tests).
    #[cfg(test)]
    pub(crate) fn composer_is_focus(&self) -> bool {
        self.inner().is_some_and(|inner| inner.composer.is_focus())
    }

    /// Puts `text` in the composer, as typing it would (tests).
    #[cfg(test)]
    pub(crate) fn set_draft(&self, text: &str) {
        if let Some(inner) = self.inner() {
            inner.composer.set_text(text);
        }
    }

    /// Stops the thread's agent process and starts it again on the same conversation (a
    /// recovery tool: Restart Agent in the window menu).
    pub fn restart_agent(&self) {
        if let Some(inner) = self.inner() {
            inner.backend.reload_session();
            inner.refresh_status();
        }
    }

    /// Goes to the newest message and follows the stream again.
    pub fn scroll_to_end(&self) {
        if let Some(inner) = self.inner() {
            inner.transcript.scroll_to_end();
        }
    }

    /// Brings the transcript item `id` (a stored item id, as message search names it) into view,
    /// opening any card it sits in. False when the view does not hold it: older than the history
    /// the thread replays, or no longer there.
    pub fn show_item(&self, id: &str) -> bool {
        let Some(inner) = self.inner() else {
            return false;
        };
        let held = inner
            .model
            .try_borrow()
            .is_ok_and(|model| model.get(id).is_some());
        if held {
            inner.transcript.scroll_to_card(id);
        }
        held
    }

    /// Whether a jump to an item ([`Self::show_item`]) is still waiting for its row to be laid
    /// out (its page was not on screen yet, say): showing the thread then keeps it.
    pub fn jump_pending(&self) -> bool {
        self.inner()
            .is_some_and(|inner| inner.transcript.jump_pending())
    }

    /// Whether item `id`'s row is on screen in the transcript, and whether the transcript is
    /// at its newest end (tests).
    #[cfg(test)]
    pub(crate) fn item_in_view(&self, id: &str) -> (bool, bool) {
        self.inner().map_or((false, false), |inner| {
            (inner.transcript.row_in_view(id), inner.transcript.at_end())
        })
    }

    /// The item a jump the transcript has not placed yet goes to (tests).
    #[cfg(test)]
    pub(crate) fn pending_jump_id(&self) -> Option<String> {
        self.inner()
            .and_then(|inner| inner.transcript.pending_jump_id())
    }

    /// The thread's mode as its replayed history last set it (what the picker shows), so a
    /// reopened thread's session starts in it; `None` when the history never changed it.
    pub fn replayed_mode(&self) -> Option<Mode> {
        self.inner().and_then(|i| i.model.borrow().mode)
    }

    /// Re-reads [`ChatBackend::status`] into the header (after an external switch).
    pub fn refresh_status(&self) {
        if let Some(inner) = self.inner() {
            inner.refresh_status();
        }
    }

    /// When this thread offers to compact as its context runs low (Settings → General →
    /// Threads). Applies at once: the gauge is drawn against it, and an offer shown under the
    /// old setting goes when the new one says the context is not low (or never to offer).
    pub fn set_context_warning(&self, warning: ContextWarning) {
        if let Some(inner) = self.inner() {
            inner.apply_context_warning(warning);
        }
    }

    /// What the low-context offer says while shown, and its buttons (tests).
    #[cfg(test)]
    pub(crate) fn context_offer(&self) -> Option<(String, Vec<(String, bool)>)> {
        self.inner().and_then(|inner| inner.context_offer.shown())
    }

    /// Presses a button of the low-context offer (`None`: Dismiss), as a click would (tests).
    #[cfg(test)]
    pub(crate) fn press_context_offer(&self, action: Option<MeterAction>) {
        if let Some(inner) = self.inner() {
            inner.context_offer.press(action);
        }
    }

    /// Scales the app's text (the one app-wide scale, [`crate::style::set_text_scale`]: this
    /// view, the sidebar, Settings and every dialog alike), and moves this view's header
    /// breakpoints with it.
    pub fn set_text_scale(&self, scale: f64) {
        let scale = crate::style::clamp_text_scale(scale);
        crate::style::set_text_scale(scale);
        if let Some(inner) = self.inner() {
            inner.header.set_text_scale(scale);
        }
    }
}

impl Inner {
    /// Removes the view's listener from the model source (app-wide objects must not keep a
    /// callback for a view that is gone).
    fn disconnect_models(&self) {
        let (source, id) = (self.models.borrow().clone(), self.model_conn.take());
        if let (Some(source), Some(id)) = (source, id) {
            source.disconnect(id);
        }
    }

    fn view(&self) -> Option<ChatView> {
        self.widget.upgrade()
    }

    fn panel_ctx(&self) -> Option<PanelCtx> {
        Some(PanelCtx {
            backend: self.backend.clone(),
            requests: self.requests.clone(),
            parent: self.view()?.upcast(),
            models: self.models.borrow().clone(),
            model_listener: self.model_listener.clone(),
        })
    }

    fn emit(&self, action: ViewAction) {
        let handlers: Vec<_> = self.actions.borrow().clone();
        if handlers.is_empty() {
            tracing::info!(?action, "chat view action has no handler yet");
        }
        for h in handlers {
            h(&action);
        }
    }

    fn apply(self: &Rc<Self>, env: &Envelope) {
        self.note_image(env);
        let driver = self.backend.driver();
        for id in model::begun(env, driver) {
            self.activity_panel.tell(activity_panel::News::Began(id));
        }
        self.activity
            .borrow_mut()
            .apply_root(env, Some(activity_map::now_ms()));
        self.queue_activity();
        // Clone out of the cell: observers repaint widgets, which must not re-enter this borrow.
        let account = self.account.borrow().clone();
        if let Some(account) = account {
            account.observe(driver, env);
        }
        let mut changes = self.model.borrow_mut().apply(env, driver);
        let launched = env.item.as_ref();
        let launched = launched.filter(|id| self.model.borrow().launches(id, &env.event));
        if let Some(id) = launched {
            let began = activity_panel::News::Began(id.clone());
            self.activity_panel.tell(began);
            self.subagent_changes.borrow_mut().push(id.clone());
            self.queue_flush();
        }
        // A process on another profile or model server has another window, even on the same
        // agent and model id: its predecessor's reading (and crossing) means nothing now. The
        // first start only records where it runs.
        if matches!(env.event, Event::SessionStarted { .. }) {
            let source = self.backend.launch_source();
            let previous = self.shown_source.replace(Some(source.clone()));
            if previous.is_some_and(|p| p != source) {
                changes.extend(self.model.borrow_mut().clear_gauge());
            }
        }
        self.handle(changes);
        if matches!(env.event, Event::TurnCompleted { .. }) && polls_context(driver) {
            self.poll_context_soon();
        }
        // Phase changes are discrete events: never walk the transcript for each text delta. The
        // agent's first answer (or its exit) ends its "Starting…" or "Resuming…".
        if self.backend.lifecycle() != self.shown_lifecycle.get()
            || matches!(
                env.event,
                Event::ItemStarted { .. }
                    | Event::ItemCompleted { .. }
                    | Event::ApprovalRequested { .. }
                    | Event::ApprovalResolved { .. }
                    | Event::ApprovalExpired
                    | Event::QuestionRequested { .. }
                    | Event::QuestionResolved { .. }
                    | Event::FormRequested { .. }
                    | Event::FormResolved { .. }
            )
        {
            self.refresh_status();
        }
    }

    fn handle(self: &Rc<Self>, changes: Vec<Change>) {
        // The shelf reads only approvals, questions and forms: a streamed delta (an assistant,
        // reasoning or tool item's update) or a new row of another kind never moves it, so
        // only other changes rescan the transcript for it.
        let shelf = {
            let model = self.model.borrow();
            changes.iter().any(|change| match change {
                Change::Added(id) | Change::Updated(id) => model.get(id).is_none_or(|item| {
                    matches!(
                        item.body,
                        model::Body::Approval(_) | model::Body::Question(_) | model::Body::Form(_)
                    )
                }),
                _ => true,
            })
        };
        // A sub-agent or one of its steps coming or changing moves the explorer: noted here,
        // refreshed with the next flush, once per frame (other items never touch it).
        {
            let model = self.model.borrow();
            let mut noted = self.subagent_changes.borrow_mut();
            for change in &changes {
                if let Change::Added(id) | Change::Updated(id) = change {
                    if model.in_subagent(id) && !noted.contains(id) {
                        noted.push(id.clone());
                    }
                }
            }
            if !noted.is_empty() {
                drop((noted, model));
                self.queue_flush();
            }
        }
        for change in changes {
            match change {
                Change::Added(id) => {
                    // Rows are built at once; a pending update for them is redundant.
                    self.dirty.borrow_mut().retain(|d| *d != id);
                    self.transcript.added(&self.model.borrow(), &id);
                }
                Change::Updated(id) => {
                    let mut dirty = self.dirty.borrow_mut();
                    if !dirty.contains(&id) {
                        dirty.push(id);
                    }
                    drop(dirty);
                    self.queue_flush();
                }
                Change::Removed(id) => {
                    self.dirty.borrow_mut().retain(|d| d != &id);
                    self.transcript.removed(&self.model.borrow(), &id);
                }
                Change::Plan => self.plan.set(&self.model.borrow().plan),
                Change::Gauge => {
                    let gauge = self.model.borrow().gauge;
                    self.header.set_gauge(gauge.as_ref());
                    self.offer_if_low(gauge.as_ref());
                }
                Change::Mode => {
                    let mode = self.model.borrow().mode;
                    // Entering dangerous permissive mode answers the workers already waiting.
                    // A forced one never does: the user did not choose it.
                    if mode == Some(Mode::Bypass) {
                        self.queue_worker_flush();
                    }
                    self.sync_mode_header(self.backend.status().mode);
                }
                Change::Running => self.refresh_status(),
                Change::Workers => {
                    let ids: Vec<_> = self
                        .model
                        .borrow()
                        .subagents()
                        .into_iter()
                        .filter(|a| a.lifecycle.is_some())
                        .map(|a| a.id)
                        .collect();
                    self.refresh_subagents(&ids);
                }
                // The hint names the `$ skills` trigger only once the agent lists skills.
                Change::Commands => self.composer.refresh_placeholder(),
                Change::Control { request, result } => self.control_result(&request, result),
            }
        }
        // Model and agent changes arrive as several event kinds; the header is cheap to redo.
        self.refresh_agent_chip();
        self.header
            .set_extra_access(self.model.borrow().extra_access());
        if shelf {
            self.refresh_interruption();
        }
    }

    fn queue_flush(self: &Rc<Self>) {
        if self.flush_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.flush_queued.set(false);
                let ids: Vec<String> = std::mem::take(&mut *inner.dirty.borrow_mut());
                let model = inner.model.borrow();
                let mut seen = HashSet::new();
                for id in ids.iter().filter(|id| seen.insert(id.as_str())) {
                    inner.transcript.updated(&model, id);
                }
                let mut changed = std::mem::take(&mut *inner.subagent_changes.borrow_mut());
                // Read once a frame, not for every piece of a command's output.
                for id in seen.iter().filter(|id| model.is_launch(id)) {
                    if !changed.iter().any(|c| c == id) {
                        changed.push((*id).to_owned());
                    }
                }
                drop(model);
                if !changed.is_empty() {
                    inner.refresh_subagents(&changed);
                }
            }
        });
    }

    /// The header's sub-agent list, and the open sub-agent panel (adding its new steps and
    /// updating the `changed` ones), from the model.
    fn refresh_subagents(&self, changed: &[String]) {
        let model = self.model.borrow();
        let own = model.subagents();
        let agents = Transcript::with_supervised(own.clone(), self.delegation.borrow().summaries());
        // Every sub-agent the thread started: the running ones first, then the finished ones
        // with how they ended (a replayed thread, or one whose sub-agents are all done, still
        // lists them).
        self.subagent_button.set(&subagents::running_first(&agents));
        if let Some(panel) = self.subagent_panel.borrow().as_ref() {
            let summary = agents.iter().find(|a| a.id == panel.id());
            panel.refresh(&model, summary, &changed.iter().cloned().collect());
        }
        drop(model);
        // A background task moves under its sub-agent once that is known.
        let tasks = self.panel_tasks(&own);
        self.map.set_tasks(tasks.clone());
        self.activity_panel.set_tasks(tasks);
        self.draw_panel(&agents);
    }

    /// Expands every sub-agent card in the thread, or collapses them all when every one is
    /// already open (Ctrl+Shift+A). False when the thread has none.
    fn toggle_all_subagents(self: &Rc<Self>) -> bool {
        let (ids, expand) = {
            let model = self.model.borrow();
            let ids: Vec<String> = model.subagents().into_iter().map(|a| a.id).collect();
            let expand = ids
                .iter()
                .any(|id| model.get(id).is_some_and(|item| !item.expanded));
            (ids, expand)
        };
        if ids.is_empty() {
            return false;
        }
        for id in ids {
            self.row_event(RowEvent::Toggle {
                id,
                expanded: expand,
            });
        }
        true
    }

    /// The thread's keys for its pending approval and its sub-agent cards: active while focus is
    /// in this thread, in the capture phase so they reach it before the composer, and each lets
    /// its key through when there is nothing for it to do (Ctrl+Backspace still deletes a word,
    /// Ctrl+Enter is untouched, when no approval is waiting).
    fn install_shortcuts(self: &Rc<Self>, view: &gtk4::Widget) {
        let controller = gtk4::ShortcutController::new();
        controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
        controller.set_scope(gtk4::ShortcutScope::Local);
        use agent_core::event::Decision;
        let approvals = [
            ("<Control>Return|<Control>KP_Enter", Decision::Allow),
            (
                "<Control><Shift>Return|<Control><Shift>KP_Enter",
                Decision::AllowForSession,
            ),
            (
                "<Control><Alt>Return|<Control><Alt>KP_Enter",
                Decision::AllowAlways,
            ),
            ("<Control>BackSpace", Decision::Deny),
            ("<Control>period", Decision::Cancel),
        ];
        for (keys, decision) in approvals {
            let weak = Rc::downgrade(self);
            let action = gtk4::CallbackAction::new(move |_, _| {
                let answered = weak
                    .upgrade()
                    .is_some_and(|inner| inner.interruption.answer(decision));
                if answered {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            controller.add_shortcut(gtk4::Shortcut::new(
                gtk4::ShortcutTrigger::parse_string(keys),
                Some(action),
            ));
        }
        let weak = Rc::downgrade(self);
        let toggle = gtk4::CallbackAction::new(move |_, _| {
            if weak
                .upgrade()
                .is_some_and(|inner| inner.toggle_all_subagents())
            {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        controller.add_shortcut(gtk4::Shortcut::new(
            gtk4::ShortcutTrigger::parse_string("<Control><Shift>a"),
            Some(toggle),
        ));
        view.add_controller(controller);
    }

    /// Shows one sub-agent on its own, in a dialog that follows it until closed.
    fn open_subagent(self: &Rc<Self>, id: &str) {
        if self.open_worker(id) || self.open_nested(id) {
            return;
        }
        let panel = subagents::SubagentPanel::new(id, self.row_sink.clone());
        let weak = Rc::downgrade(self);
        panel.set_refresher(move || {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_subagents(&[]);
            }
        });
        {
            let model = self.model.borrow();
            let summary = model.subagents().into_iter().find(|a| a.id == id);
            panel.refresh(&model, summary.as_ref(), &HashSet::new());
        }
        let weak = Rc::downgrade(self);
        let shown = id.to_owned();
        adw::prelude::AdwDialogExt::connect_closed(panel.dialog(), move |_| {
            if let Some(inner) = weak.upgrade() {
                let mut open = inner.subagent_panel.borrow_mut();
                if open.as_ref().is_some_and(|p| p.id() == shown) {
                    *open = None;
                }
            }
        });
        self.present_dialog(panel.dialog());
        *self.subagent_panel.borrow_mut() = Some(panel);
    }

    /// Presents `dialog` on the view's window. False when the view is not in one (yet): a dialog
    /// needs a window to sit on.
    pub(super) fn present_dialog(&self, dialog: &adw::Dialog) -> bool {
        let Some(parent) = self.widget.upgrade().filter(|w| w.root().is_some()) else {
            return false;
        };
        adw::prelude::AdwDialogExt::present(dialog, Some(&parent));
        true
    }

    /// What runs in the background, for the activity panel, from the model. `own`: the model's
    /// [`Transcript::subagents`], which the caller has already computed. A sub-agent the thread
    /// knows has a card of its own, so it is not listed twice.
    fn panel_tasks(&self, own: &[model::SubagentSummary]) -> Vec<activity_panel::PanelTask> {
        let readable = self.backend.status().capabilities.task_output;
        let model = self.model.borrow();
        let workers = self.delegation.borrow();
        let carded = |task: &BackgroundTask| {
            // Claude's tasks name their `Agent` call; a provider worker is its own item.
            let id = task.tool_use_id.as_deref().unwrap_or(&task.id);
            own.iter().any(|a| a.id == id) || workers.has_worker(id)
        };
        let tasks = model.background.iter();
        tasks
            .filter(|task| task.kind != BackgroundTaskKind::Agent || !carded(task))
            .map(|task| activity_panel::PanelTask {
                worker: None,
                owner: task
                    .tool_use_id
                    .as_deref()
                    .and_then(|call| model.starter_of(call)),
                openable: readable && task.kind != BackgroundTaskKind::Agent,
                task: task.clone(),
            })
            .chain(workers.tasks(|worker| self.backend.worker_process(worker)))
            .collect()
    }

    /// Draws the activity panel. `agents`: the model's sub-agents with the delegation registry's
    /// workers.
    fn draw_panel(&self, agents: &[model::SubagentSummary]) {
        let nested = self.delegation.borrow().nested();
        let waiting = agents.iter().chain(&nested).filter(|a| a.waiting_on_user);
        self.map
            .set_waiting(waiting.map(|a| a.id.clone()).collect());
        let model = self.model.borrow();
        if nested.is_empty() {
            self.activity_panel.set(&model, agents);
        } else {
            self.activity_panel.set(&model, &[agents, &nested].concat());
        }
    }

    /// Opens what a card of the activity panel stands for.
    fn open_card(self: &Rc<Self>, key: &activity_panel::Key) {
        match key {
            activity_panel::Key::Agent(id) => self.open_subagent(id),
            activity_panel::Key::Task(key) => {
                // One that has just finished can still be read once more.
                let task = self
                    .listed_task(key)
                    .or_else(|| self.activity_panel.ended_task(key))
                    .or_else(|| self.map.ended_task(key));
                if let Some(task) = task {
                    self.open_task_output(&task);
                }
            }
        }
    }

    /// The background task `key` names, while it runs.
    fn listed_task(&self, key: &activity_panel::TaskKey) -> Option<activity_panel::PanelTask> {
        let own = self.model.borrow().subagents();
        self.panel_tasks(&own).into_iter().find(|t| t.key() == *key)
    }

    /// Shows one background task's output in a dialog, read from the agent once a second until
    /// the dialog closes or the task has ended (then once more, for its last lines).
    fn open_task_output(self: &Rc<Self>, task: &activity_panel::PanelTask) {
        let panel = background::TaskOutputPanel::new(task);
        if !self.present_dialog(panel.dialog()) {
            return;
        }
        *self.task_panel.borrow_mut() = Some(panel.clone());
        if self.poll_task_output(&panel) == glib::ControlFlow::Break {
            return;
        }
        let weak = Rc::downgrade(self);
        let panel = Rc::downgrade(&panel);
        glib::timeout_add_local(std::time::Duration::from_secs(1), move || {
            match (weak.upgrade(), panel.upgrade()) {
                (Some(inner), Some(panel)) => inner.poll_task_output(&panel),
                _ => glib::ControlFlow::Break,
            }
        });
    }

    fn poll_task_output(&self, panel: &Rc<background::TaskOutputPanel>) -> glib::ControlFlow {
        if panel.closed() {
            let mut open = self.task_panel.borrow_mut();
            if open.as_ref().is_some_and(|p| Rc::ptr_eq(p, panel)) {
                *open = None;
            }
            return glib::ControlFlow::Break;
        }
        if let Some((worker, generation)) = &panel.task().worker {
            if self.backend.worker_process(worker) != Some(*generation) {
                panel.mark_lost();
                return glib::ControlFlow::Break;
            }
        }
        if self.listed_task(panel.task()).is_none() {
            panel.mark_ended();
        }
        if !panel.begin_read() {
            return glib::ControlFlow::Continue;
        }
        let weak = Rc::downgrade(panel);
        let reply = move |result: Result<serde_json::Value, String>| {
            if let Some(panel) = weak.upgrade() {
                panel.show(result.map(|v| payload::task_output(&v)));
            }
        };
        let task_id = panel.task().id.clone();
        match &panel.task().worker {
            // The worker's own process is asked: the thread's knows nothing of it, and may have
            // a task of the same id.
            Some((worker, generation)) => {
                let reply = std::boxed::Box::new(reply);
                let asked = self
                    .backend
                    .worker_task_output(worker, *generation, &task_id, reply);
                if !asked {
                    panel.mark_lost();
                    return glib::ControlFlow::Break;
                }
            }
            None => {
                let control = Control::TaskOutput { task_id };
                self.requests.ask(self.backend.as_ref(), control, reply);
            }
        }
        if panel.ended() {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    }

    fn control_result(&self, request: &str, result: Result<serde_json::Value, String>) {
        if self.composer.is_waiting_for(request) {
            let files = result
                .map(|v| payload::file_suggestions(&v))
                .unwrap_or_default();
            self.composer.file_reply(request, files);
            return;
        }
        self.requests.resolve(request, result);
    }

    /// Asks the agent for its context occupancy once this turn has unwound, so the gauge fills
    /// without the user opening `/context`. The reply is a `UsageUpdated` from the adapter; the
    /// request itself needs no answer here.
    fn poll_context_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else { return };
            let status = inner.backend.status();
            if !status.alive || !status.capabilities.context_usage {
                return;
            }
            inner
                .requests
                .ask(inner.backend.as_ref(), Control::ContextUsage, |_| {});
        });
    }

    fn refresh_status(&self) {
        let status = self.backend.status();
        let running = status.running_turn || self.model.borrow().running;
        // The header counts background work too, delegated workers included; the stop button
        // follows the main turn only.
        // Every sub-agent, walked out of the model once for everything below.
        let (activity, sub_agents, own, agents) = {
            let model = self.model.borrow();
            let workers = self.delegation.borrow();
            let own = model.subagents();
            let agents = Transcript::with_supervised(own.clone(), workers.summaries());
            // A worker waiting on the user holds up the thread as the agent's own request would;
            // an approval outranks a question, whoever asks.
            let activity = match (model.activity_among(running, &agents), workers.needs_user()) {
                (own @ model::Activity::NeedsApproval, _) => own,
                (_, Some(needs)) => needs,
                (own, None) => own,
            };
            let drivers = Transcript::running_drivers_among(&agents);
            (activity, drivers, own, agents)
        };
        // The agent's own start, resume or pause shows in the header only: the strip by the
        // composer keeps the turn's own activity.
        let lifecycle = self.backend.lifecycle();
        self.shown_lifecycle.set(lifecycle);
        self.header
            .set_activity(&activity.clone().with_lifecycle(lifecycle));
        let stop_note = status.capabilities.unsupported_note(
            agent_core::caps::Feature::InterruptKeepsProcess,
            status.driver.info().label,
        );
        self.thinking.set(&activity, status.driver, &sub_agents);
        self.activity_panel.set_session(status.driver, &activity);
        let tasks = self.panel_tasks(&own);
        self.map.set_tasks(tasks.clone());
        if self.activity_panel.set_tasks(tasks) {
            self.draw_panel(&agents);
        }
        self.composer.set_running(running, stop_note.as_deref());
        self.refresh_agent_chip();
        self.sync_mode_header(status.mode);
        self.header.set_meter_actions(
            status.capabilities.compact_command.as_deref(),
            status.driver.info().label,
            running,
            status.capabilities.context_usage,
        );
        self.context_offer
            .set_actions(&agent_core::context_meter::offer_actions(
                status.capabilities.compact_command.as_deref(),
                status.driver.info().label,
                running,
            ));
        self.refresh_interruption();
        self.composer.refresh_placeholder();
    }

    /// The mode picker as the model has it: its mode (else `fallback`), the next turn's, and the
    /// forced lock last, so nothing that redraws the mode clears the lock.
    fn sync_mode_header(&self, fallback: Mode) {
        let model = self.model.borrow();
        self.header.set_mode(model.mode.unwrap_or(fallback));
        self.header.set_pending_mode(model.pending_mode);
        self.header.set_forced(model.forced.as_deref());
    }

    fn refresh_agent_chip(&self) {
        let status = self.backend.status();
        let model = status.model.clone().or_else(|| {
            status
                .pending_model
                .is_none()
                .then(|| self.model.borrow().current_model().map(str::to_owned))
                .flatten()
        });
        // Which of the agent's servers: three Ollama servers all read "Local" otherwise.
        let server = self
            .models
            .borrow()
            .as_ref()
            .and_then(|source| source.current_server());
        let chip = AgentChip {
            driver: status.driver,
            server,
            model,
            pending_model: status.pending_model,
            effort: status.effort,
            commands: status.commands,
        };
        if self.shown_chip.borrow().as_ref() == Some(&chip) {
            return;
        }
        self.header.set_agent(
            chip.driver,
            chip.server.as_deref(),
            chip.model.as_deref(),
            chip.pending_model.as_deref(),
            chip.effort.as_deref(),
        );
        *self.shown_chip.borrow_mut() = Some(chip);
        // A new thread's empty transcript lights its agent's dot; a switch moves the light.
        self.transcript.set_agent(status.driver);
        // The composer's hint names the agent too: it must follow a switch, which arrives as
        // events and never goes through `refresh_status` (that only runs on running changes).
        self.composer.refresh_placeholder();
        let usage = self.usage.borrow().clone();
        if let Some(usage) = usage {
            usage.set_filter(Some(status.driver));
        }
    }

    fn connect_header(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.header
            .chip
            .connect_clicked(on_inner_ref(&weak, |inner, _: &gtk4::Button| {
                inner.run_action(BuiltinAction::OpenModelPicker, "")
            }));
        // The gauge opens a popover; the action the user picks arrives here once it has closed.
        self.header.connect_meter_action({
            let weak = weak.clone();
            move |action| {
                if let Some(inner) = weak.upgrade() {
                    inner.run_meter_action(action);
                }
            }
        });
        // The low-context offer: only a press acts, through the popover's own path. A press that
        // a running turn holds back leaves the offer up; Dismiss takes it down until the next
        // crossing.
        self.context_offer.connect_pick({
            let weak = weak.clone();
            move |pick| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                // A press on an offer already taken down (still sliding away) does nothing.
                if !inner.context_offer.is_shown() {
                    return;
                }
                match pick {
                    None => inner.context_offer.hide(),
                    Some(action) => {
                        let status = inner.backend.status();
                        if status.running_turn || inner.model.borrow().running {
                            return;
                        }
                        inner.context_offer.hide();
                        inner.run_meter_action(action);
                    }
                }
            }
        });
        self.header.mode.connect_selected_notify(on_inner_ref(
            &weak,
            |inner, dd: &gtk4::DropDown| {
                if inner.header.mode_guard.get() {
                    return;
                }
                let Some(mode) = MODES.get(dd.selected() as usize).copied() else {
                    return;
                };
                // Never offered as a default: session-only, and only once confirmed.
                if mode == Mode::Bypass {
                    inner.confirm_bypass();
                    return;
                }
                inner.set_mode(mode, true);
            },
        ));
    }

    /// Asks before dangerous permissive mode, every time it is picked. Until the user agrees, the
    /// picker shows the mode still running; Cancel (the default, and Escape) changes nothing.
    fn confirm_bypass(self: &Rc<Self>) {
        self.refresh_status();
        if self.refuse_remote_bypass() {
            return;
        }
        let weak = Rc::downgrade(self);
        panels::confirm_bypass(&self.header.mode, self.backend.status().driver, move || {
            if let Some(inner) = weak.upgrade() {
                inner.set_mode(Mode::Bypass, false);
            }
        });
    }

    /// A thread on another machine offers no dangerous permissive mode: says why, keeps the
    /// picker on the running mode, and is true (nothing is asked of the backend or the user).
    fn refuse_remote_bypass(self: &Rc<Self>) -> bool {
        if !self.backend.status().remote {
            return false;
        }
        let changes = self
            .model
            .borrow_mut()
            .push_notice(crate::chat::session::REMOTE_NO_BYPASS, Tone::Warning);
        self.handle(changes);
        self.refresh_status();
        true
    }

    /// Asks the backend for `mode`; false when the agent has no such mode (nothing was asked).
    fn set_mode(self: &Rc<Self>, mode: Mode, header_pick: bool) -> bool {
        if mode == Mode::Bypass && self.refuse_remote_bypass() {
            return false;
        }
        let status = self.backend.status();
        let caps = &status.capabilities;
        if mode == Mode::Plan && !caps.plan_mode {
            let changes = self
                .model
                .borrow_mut()
                .push_notice("This agent has no read-only planning mode.", Tone::Warning);
            self.handle(changes);
            self.refresh_status();
            return false;
        }
        // Forced into dangerous permissive mode, any mode is kept for later, and nothing restarts.
        let forced = self.model.borrow().forced.is_some();
        if mode == Mode::Ask && !forced {
            if let Some(note) = caps.unsupported_note(
                agent_core::caps::Feature::LiveApprovals,
                self.backend.status().driver.info().label,
            ) {
                let changes = self.model.borrow_mut().push_notice(note, Tone::Warning);
                self.handle(changes);
                self.refresh_status();
                return false;
            }
        }
        if !forced && mode_change_asks_first(&status, mode) {
            self.refresh_status();
            let weak = Rc::downgrade(self);
            header::confirm_mode_switch(&self.header.mode, move || {
                let Some(inner) = weak.upgrade() else { return };
                // A dialog can outlive an agent switch. Never apply its choice to another agent.
                if inner.backend.status().driver == status.driver {
                    inner.apply_mode_choice(mode, header_pick);
                }
            });
            return false;
        }
        self.apply_mode_choice(mode, header_pick);
        true
    }

    fn apply_mode_choice(&self, mode: Mode, header_pick: bool) {
        self.backend.set_mode(mode);
        if header_pick {
            let driver = self.backend.status().driver;
            self.emit(ViewAction::ModeChosen { driver, mode });
        }
    }

    /// Takes the quick-reply chips away and hands focus back to the composer.
    fn dismiss_quick_replies(self: &Rc<Self>) {
        let changes = self.model.borrow_mut().dismiss_quick_replies();
        self.handle(changes);
        self.composer.grab_focus();
    }

    fn row_event(self: &Rc<Self>, e: RowEvent) {
        match e {
            RowEvent::Toggle { id, expanded } => {
                self.model.borrow_mut().set_expanded(&id, expanded);
                self.transcript.updated(&self.model.borrow(), &id);
                // The same card may be open in the sub-agent panel too.
                if self.model.borrow().in_subagent(&id) {
                    self.subagent_changes.borrow_mut().push(id);
                    self.queue_flush();
                }
            }
            RowEvent::Approve {
                request,
                decision,
                custom_rule,
            } => {
                let changes = self
                    .model
                    .borrow_mut()
                    .mark_approval_sent(&request, decision);
                self.handle(changes);
                self.backend
                    .respond_approval_with_rule(&request, decision, custom_rule);
                // The decision is made: typing goes back to the composer, not the spent card.
                self.composer.grab_focus();
            }
            RowEvent::Answer {
                request,
                answers,
                annotations,
            } => {
                let changes = self.model.borrow_mut().mark_questions_sent(&request);
                self.handle(changes);
                self.backend
                    .answer_questions(&request, answers, annotations);
                self.composer.grab_focus();
            }
            RowEvent::Form {
                request,
                action,
                content,
            } => {
                let changes = self.model.borrow_mut().mark_form_sent(&request);
                self.handle(changes);
                if self.backend.respond_form(&request, action, content) {
                    self.composer.grab_focus();
                } else {
                    // Refused: the card is answerable again, with a line saying so.
                    let changes = self.model.borrow_mut().mark_form_refused(&request);
                    self.handle(changes);
                }
            }
            RowEvent::QuickReply { text } => self.composer.fill(&text),
            RowEvent::DismissQuickReplies => self.dismiss_quick_replies(),
            RowEvent::StopQuickReplies => {
                self.dismiss_quick_replies();
                self.emit(ViewAction::StopQuickReplies);
            }
            RowEvent::LoadDiff { id } => self.load_diff(&id),
            RowEvent::ReviewComment(comment) => self.emit(ViewAction::ReviewComment(comment)),
            RowEvent::ShowChanges => self.emit(ViewAction::ShowChanges),
            RowEvent::OpenDiff { id } => {
                let source = self.diffs.borrow().clone();
                if let (Some(source), Some(ask)) = (source, self.diff_ask(&id)) {
                    source.open_external(ask);
                }
            }
            RowEvent::OpenEditor { id } => {
                let source = self.diffs.borrow().clone();
                if let (Some(source), Some(ask)) = (source, self.diff_ask(&id)) {
                    source.open_in_editor(ask, self.transcript.widget().clone().upcast());
                }
            }
            RowEvent::OpenLocation { location } => {
                let source = self.diffs.borrow().clone();
                if let Some(source) = source {
                    source.open_location(location, self.transcript.widget().clone().upcast());
                }
            }
            RowEvent::OpenImage { item, image } => {
                let from = self.transcript.widget().clone().upcast();
                let place = image_gallery::OpenedFrom {
                    worker: None,
                    run: None,
                    item: &item,
                };
                self.open_image(&from, place, &image);
            }
        }
    }

    /// What a file-change card asks the diff source about: its id and tool input.
    fn diff_ask(&self, id: &str) -> Option<DiffAsk> {
        let model = self.model.borrow();
        let item = model.get(id)?;
        let model::Body::Tool(tool) = &item.body else {
            return None;
        };
        let input = match &tool.input {
            Some(v) if !v.is_null() => v.clone(),
            _ => serde_json::from_str(&tool.input_text).unwrap_or(serde_json::Value::Null),
        };
        Some(DiffAsk {
            item: id.to_owned(),
            input,
        })
    }

    /// A card's "View diff": asks the source and hands the answer back to that card.
    fn load_diff(self: &Rc<Self>, id: &str) {
        let source = self.diffs.borrow().clone();
        let (Some(source), Some(ask)) = (source, self.diff_ask(id)) else {
            self.show_diff(id, &Err("No diff is available for this edit.".to_owned()));
            return;
        };
        let (weak, id) = (Rc::downgrade(self), id.to_owned());
        source.load(
            ask,
            Box::new(move |reply| {
                if let Some(inner) = weak.upgrade() {
                    inner.show_diff(&id, &reply);
                }
            }),
        );
    }

    /// A computed diff goes to every copy of the card: the transcript's and, for a sub-agent's
    /// edit, the open panel's.
    fn show_diff(&self, id: &str, reply: &super::DiffReply) {
        self.transcript.show_diff(id, reply);
        if let Some(panel) = self.subagent_panel.borrow().as_ref() {
            panel.show_diff(id, reply);
        }
    }

    /// Runs a built-in locally. `args` is whatever followed the command name.
    fn run_action(self: &Rc<Self>, action: BuiltinAction, args: &str) {
        let status = self.backend.status();
        match action {
            BuiltinAction::OpenModelPicker => {
                if let Some(ctx) = self.panel_ctx() {
                    panels::model_picker(&ctx);
                }
            }
            BuiltinAction::OpenMcpPanel => {
                if let Some(ctx) = self.panel_ctx() {
                    panels::mcp_panel(&ctx);
                }
            }
            BuiltinAction::OpenSettings => {
                if let Some(ctx) = self.panel_ctx() {
                    panels::settings_panel(&ctx);
                }
            }
            BuiltinAction::OpenUsage => {
                if let Some(ctx) = self.panel_ctx() {
                    panels::usage_panel(&ctx);
                }
            }
            BuiltinAction::OpenContext => {
                if !status.capabilities.context_usage {
                    return;
                }
                let gauge = self.model.borrow().gauge;
                if let Some(ctx) = self.panel_ctx() {
                    panels::context_panel(&ctx, gauge);
                }
            }
            BuiltinAction::Compact => match compact_text(&status.capabilities) {
                Some(text) => self.backend.send_prompt(&text),
                None => {
                    let changes = self.model.borrow_mut().push_notice(
                        format!(
                            "{} has no compaction command, so the conversation continues in a \
                             new thread with a budgeted summary.",
                            status.driver.info().label
                        ),
                        Tone::Info,
                    );
                    self.handle(changes);
                    self.emit(ViewAction::CompactByHandoff);
                }
            },
            BuiltinAction::SetMode => match typeahead::parse_mode(args) {
                Some(Mode::Bypass) => self.confirm_bypass(),
                Some(mode) => {
                    self.set_mode(mode, false);
                }
                None => {
                    // No (or an unknown) argument: open the dropdown instead of guessing.
                    if !args.is_empty() {
                        let changes = self.model.borrow_mut().push_notice(
                            format!("Unknown mode “{args}”. Use plan, default or accept-edits."),
                            Tone::Warning,
                        );
                        self.handle(changes);
                    }
                    self.header.mode.activate();
                }
            },
            BuiltinAction::Handoff => {
                let target = typeahead::parse_driver(args);
                self.emit(ViewAction::Handoff { target });
            }
            BuiltinAction::Fork => match agent_core::commands::fork_place(args) {
                Some(agent_core::commands::ForkPlace::Here) => self.emit(ViewAction::Fork),
                Some(agent_core::commands::ForkPlace::Worktree) => {
                    self.emit(ViewAction::ForkInWorktree)
                }
                None => {
                    let changes = self.model.borrow_mut().push_notice(
                        format!(
                            "Unknown option “{args}”. Use /fork, or /fork worktree for a fork in \
                             an isolated worktree of its own."
                        ),
                        Tone::Warning,
                    );
                    self.handle(changes);
                }
            },
            BuiltinAction::CompareForks => self.emit(ViewAction::CompareForks),
            BuiltinAction::OpenImages => self.emit(ViewAction::ShowImages),
            BuiltinAction::AskSeveral => {
                let draft = args.trim();
                let initial = (!draft.is_empty()).then(|| draft.to_owned());
                self.emit(ViewAction::AskSeveral(initial));
            }
            BuiltinAction::Rewind => self.emit(ViewAction::Rewind),
            BuiltinAction::NewThread => self.emit(ViewAction::NewThread),
            BuiltinAction::Schedule => {
                let initial = (!args.trim().is_empty()).then(|| args.trim().to_owned());
                self.emit(ViewAction::Schedule {
                    initial,
                    has_images: false,
                    clear_composer: false,
                });
            }
            BuiltinAction::Help => {
                let changes = self.model.borrow_mut().push_notice(
                    help_text(&status.capabilities, status.driver.info().label),
                    Tone::Info,
                );
                self.handle(changes);
            }
        }
    }
}

/// Whether the host must ask for the context gauge itself after each turn. Codex pushes its
/// occupancy (`thread/tokenUsage/updated`); Claude and agy report it only when asked
/// (`get_context_usage`, agy's running token count), which left Claude's gauge empty. The Local
/// agent's runner sends its own after every request.
fn polls_context(driver: Driver) -> bool {
    !matches!(driver, Driver::Codex | Driver::Local)
}

/// Images dropped anywhere on the thread (its transcript or its composer) are attached to the
/// next message; the composer shows "Drop images to attach" while they are over it. Files that
/// are not images are refused with a toast.
fn image_drop_target(composer: &Rc<Composer>) -> gtk4::DropTarget {
    let target = gtk4::DropTarget::new(glib::Type::INVALID, gdk::DragAction::COPY);
    target.set_types(&[gdk::FileList::static_type(), gdk::Texture::static_type()]);
    let weak = Rc::downgrade(composer);
    target.connect_enter(move |_, _, _| {
        if let Some(c) = weak.upgrade() {
            c.set_drop_hint(true);
        }
        gdk::DragAction::COPY
    });
    let weak = Rc::downgrade(composer);
    target.connect_leave(move |_| {
        if let Some(c) = weak.upgrade() {
            c.set_drop_hint(false);
        }
    });
    let weak = Rc::downgrade(composer);
    target.connect_drop(move |_, value, _, _| {
        let Some(c) = weak.upgrade() else {
            return false;
        };
        c.set_drop_hint(false);
        if let Ok(files) = value.get::<gdk::FileList>() {
            let paths: Vec<_> = files.files().iter().filter_map(|f| f.path()).collect();
            let (images, others): (Vec<_>, Vec<_>) = paths
                .into_iter()
                .partition(|p| composer::looks_like_image(p));
            if !others.is_empty() {
                c.notify_host("Only images can be attached");
            }
            for path in images {
                let what = composer::file_label(&path);
                c.add_image(crate::attachments::Source::File(path), what);
            }
            return true;
        }
        if let Ok(texture) = value.get::<gdk::Texture>() {
            c.add_image(
                crate::attachments::Source::Texture(texture),
                "Dropped image".to_owned(),
            );
            return true;
        }
        false
    });
    target
}

/// Why the thread's agent cannot take images, in its own words ("Antigravity can't take images
/// (its input is text only)."), or `None` when it can. A session that refuses them although its
/// agent takes them (Codex on another machine) says its own reason.
fn image_refusal(status: &SessionStatus) -> Option<String> {
    if let Some(why) = status.images_refused {
        return Some(why.to_owned());
    }
    status.capabilities.unsupported_note(
        agent_core::caps::Feature::ImageInput,
        status.driver.info().label,
    )
}

/// The notice for a whole prompt that is a built-in this agent cannot back (`/mcp` on Codex):
/// what it lacks, as the greyed-control tooltip would say. `None` for anything else, including
/// a command the agent lists itself (that one is the agent's to run).
fn unavailable_builtin_note(text: &str, status: &SessionStatus) -> Option<String> {
    let name = text.trim().strip_prefix('/')?.split_whitespace().next()?;
    let (_, feature) = agent_core::commands::unavailable_builtin(name, &status.capabilities)?;
    let normalized = name.to_lowercase();
    if status.commands.iter().any(|c| c.name == normalized) {
        return None;
    }
    status
        .capabilities
        .unsupported_note(feature, status.driver.info().label)
}

/// The `/help` text: the built-ins this agent can back, then the ones it cannot (with why), then
/// the keys.
fn help_text(caps: &agent_core::caps::Capabilities, agent: &str) -> String {
    let mut s = String::from("Commands\n");
    for b in builtins().iter().filter(|b| b.available(caps)) {
        let hint = b.hint.map(|h| format!(" {h}")).unwrap_or_default();
        s.push_str(&format!("  /{}{hint} — {}\n", b.name, b.description));
    }
    let mut missing: Vec<String> = builtins()
        .iter()
        .filter(|b| !b.available(caps))
        .filter_map(|b| {
            let note = caps.unsupported_note(b.feature()?, agent)?;
            Some(format!("  /{} — {note}\n", b.name))
        })
        .collect();
    // Facts no command stands for (stop, @ files, compaction, reasoning, ...) are told too.
    let command_features: Vec<_> = builtins().iter().filter_map(|b| b.feature()).collect();
    missing.extend(
        agent_core::caps::Feature::ALL
            .iter()
            .filter(|f| !command_features.contains(*f))
            .filter_map(|f| caps.unsupported_note(*f, agent))
            .map(|note| format!("  {note}\n")),
    );
    if !missing.is_empty() {
        s.push_str("\nNot available here\n");
        missing.iter().for_each(|line| s.push_str(line));
    }
    s.push_str(
        "\nKeys\n  Enter sends · Shift+Enter adds a line · Esc stops the running turn\n  \
         / commands · @ files · $ skills · ↑↓ and Tab in the list",
    );
    s
}

impl ComposerHost for Inner {
    fn ask_several(&self, draft: &str) {
        if let Some(me) = self.view().and_then(|v| v.inner()) {
            let trimmed = draft.trim();
            let initial = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            me.emit(ViewAction::AskSeveral(initial));
        }
    }

    fn submit(&self, text: &str) {
        self.submit_input(crate::chat::PromptInput::text(text));
    }

    fn submit_input(&self, input: crate::chat::PromptInput) -> bool {
        let status = self.backend.status();
        if !input.images.is_empty() {
            // Refused before anything is sent: the message and its images stay in the composer.
            if let Some(why) = image_refusal(&status) {
                self.notify(&why);
                return false;
            }
            self.transcript.scroll_to_end();
            if !status.running_turn {
                self.activity_panel.clear_finished();
                self.refresh_subagents(&[]);
            }
            if status.running_turn && status.capabilities.live_input {
                self.backend.steer_input(&input);
            } else if status.running_turn {
                self.backend.queue_input(&input);
            } else {
                self.backend.send_input(&input);
            }
            if let Some(me) = self.view().and_then(|v| v.inner()) {
                me.refresh_status();
            }
            return true;
        }
        let text = input.text.as_str();
        if let Some(cl) = typeahead::parse_command_line(text, &status.capabilities) {
            // Built-ins never reach the agent.
            if let Some(me) = self.view().and_then(|v| v.inner()) {
                me.run_action(cl.builtin.action, &cl.args);
            }
            return true;
        }
        if let Some(note) = unavailable_builtin_note(text, &status) {
            // A built-in this agent cannot back: say so rather than send it as a prompt.
            if let Some(me) = self.view().and_then(|v| v.inner()) {
                let changes = me.model.borrow_mut().push_notice(note, Tone::Info);
                me.handle(changes);
            }
            return true;
        }
        // What you just sent, and the reply to it, are where the view goes.
        self.transcript.scroll_to_end();
        // A prompt that starts a new round of work: the last one's finished workers leave the
        // dock. One sent mid-turn joins the running turn, whose finished workers stay.
        if !status.running_turn {
            self.activity_panel.clear_finished();
            self.refresh_subagents(&[]);
        }
        if status.running_turn && status.capabilities.live_input {
            // Straight to the agent, which takes it into the running turn.
            self.backend.steer_prompt(text);
        } else if status.running_turn {
            self.backend.queue_prompt(text);
        } else {
            self.backend.send_prompt(text);
        }
        // A paused agent starts again for this message: the header says "Resuming…" at once.
        if let Some(me) = self.view().and_then(|v| v.inner()) {
            me.refresh_status();
        }
        true
    }

    fn interrupt(&self) {
        self.backend.interrupt();
    }

    fn running(&self) -> bool {
        self.backend.status().running_turn
    }

    fn run_builtin(&self, name: &str) {
        let Some(b) = builtins().iter().find(|b| b.name == name) else {
            return;
        };
        if let Some(me) = self.view().and_then(|v| v.inner()) {
            me.run_action(b.action, "");
        }
    }

    fn pop_queued_prompt(&self) -> Option<String> {
        self.pop_queued_input().map(|input| input.text)
    }

    fn pop_queued_input(&self) -> Option<crate::chat::PromptInput> {
        let (id, input) = self.backend.pop_queued_input()?;
        let changes = self.model.borrow_mut().remove_item(&id);
        if let Some(me) = self.view().and_then(|v| v.inner()) {
            me.handle(changes);
        }
        Some(input)
    }

    fn image_note(&self) -> Option<String> {
        image_refusal(&self.backend.status())
    }

    fn notify(&self, text: &str) {
        if let Some(overlay) = self.view().and_then(|v| v.toast_overlay()) {
            overlay.add_toast(adw::Toast::new(text));
        }
    }

    fn schedule(&self, draft: &str, has_images: bool) {
        let initial = (!draft.trim().is_empty()).then(|| draft.to_owned());
        self.emit(ViewAction::Schedule {
            initial,
            has_images,
            clear_composer: true,
        });
    }

    fn command_items(&self, trigger: &Trigger) -> Vec<agent_core::commands::CompletionItem> {
        let status = self.backend.status();
        let saved: Vec<_> = match trigger.kind {
            agent_core::commands::TriggerKind::Slash => self
                .saved_prompts()
                .iter()
                .map(saved_prompts::completion_item)
                .collect(),
            _ => Vec::new(),
        };
        composer::items_for(trigger, &status.commands, &saved, &status.capabilities)
    }

    fn expand_saved(
        &self,
        name: &str,
        draft: &str,
        selection: Option<&str>,
        branch: Option<&agent_kit::worktree::HeadBranch>,
    ) -> Option<saved_prompts::Resolved> {
        let prompt = self
            .saved_prompts()
            .into_iter()
            .find(|p| p.name.trim().eq_ignore_ascii_case(name))?;
        let mut values = saved_prompts::Values::default();
        if let Some(dir) = self.workspace.borrow().as_deref() {
            values = values.with_folder(&dir.to_string_lossy());
        }
        // Redacted by `with_branch`, like every value. With none, `{branch}` stays to fill.
        match branch {
            Some(agent_kit::worktree::HeadBranch::Branch(b)) => values = values.with_branch(b),
            Some(other) => {
                if let Some(note) = branch_note(other) {
                    self.notify(note);
                }
            }
            None => {}
        }
        let file = saved_prompts::first_file_mention(draft).or_else(|| {
            self.prompts
                .borrow()
                .as_ref()
                .and_then(|source| source.focused_file())
        });
        if let Some(file) = file {
            values = values.with_file(&file);
        }
        // The transcript's selection, else the composer's: read only when the body asks.
        if saved_prompts::uses(&prompt.body, saved_prompts::Placeholder::Selection) {
            let picked = transcript_selection(self.transcript.widget().upcast_ref())
                .or_else(|| selection.map(str::to_owned));
            if let Some(picked) = picked {
                values = values.with_selection(&picked);
            }
        }
        let resolved = saved_prompts::expand(&prompt.body, &values);
        if resolved.selection_cut {
            self.notify(&format!(
                "The selection was cut to its first {} KB",
                saved_prompts::SELECTION_MAX_BYTES / 1024
            ));
        } else if resolved.selection_dropped {
            self.notify(
                "The selection was left out: it is one long run of text with no space or line \
                 break, too long to check for secrets",
            );
        }
        Some(resolved)
    }

    fn saved_branch_reader(&self, name: &str) -> Option<composer::BranchReader> {
        let prompt = self
            .saved_prompts()
            .into_iter()
            .find(|p| p.name.trim().eq_ignore_ascii_case(name))?;
        if !saved_prompts::uses(&prompt.body, saved_prompts::Placeholder::Branch) {
            return None;
        }
        let dir = self.workspace.borrow().clone();
        Some(Box::new(move || match dir {
            Some(dir) => agent_kit::worktree::head_branch(&dir),
            None => agent_kit::worktree::HeadBranch::NotRepository,
        }))
    }

    fn request_files(&self, query: &str) -> Option<String> {
        if self.backend.status().capabilities.file_suggestions {
            return Some(self.backend.control(Control::FileSuggestions {
                query: query.to_owned(),
            }));
        }
        // The agent lists no files: the app's own index of the thread's folder answers, off the
        // main thread. The reply goes through the same request id path as the agent's.
        let root = self.workspace.borrow().clone()?;
        let id = {
            self.file_seq.set(self.file_seq.get() + 1);
            format!("app-files-{}", self.file_seq.get())
        };
        let weak = self
            .view()
            .and_then(|v| v.inner())
            .map(|i| Rc::downgrade(&i))?;
        let (reply_id, query, seq) = (id.clone(), query.to_owned(), self.file_seq.get());
        glib::spawn_future_local(async move {
            // The folder's list is reused for a few seconds and only re-ranked per keystroke.
            // A newer query supersedes this one at each step, so stale work is dropped.
            let superseded = |inner: &Inner| inner.file_seq.get() != seq;
            // No strong reference is held across an await: the view may go away meanwhile.
            let cached = {
                let Some(inner) = weak.upgrade() else { return };
                let fresh = inner.file_index.borrow().fresh(&root);
                fresh
            };
            let list = match cached {
                Some(list) => list,
                None => {
                    let walked = root.clone();
                    let list = gtk4::gio::spawn_blocking(move || {
                        std::sync::Arc::new(workspace_files::list(&walked))
                    })
                    .await
                    .unwrap_or_default();
                    let Some(inner) = weak.upgrade() else { return };
                    inner.file_index.borrow_mut().store(&root, list.clone());
                    if superseded(&inner) {
                        return;
                    }
                    list
                }
            };
            let ranked = gtk4::gio::spawn_blocking(move || workspace_files::rank(&list, &query))
                .await
                .unwrap_or_default();
            if let Some(inner) = weak.upgrade() {
                if !superseded(&inner) {
                    inner.composer.file_reply(&reply_id, ranked);
                }
            }
        });
        Some(id)
    }

    fn placeholder(&self) -> String {
        // The question or form is above the composer, and typing is not the way to answer it.
        let waiting = match self.model.borrow().pending_interruption() {
            Some(model::PendingInterruption::Approval { .. }) => Some("Awaiting approval above…"),
            Some(model::PendingInterruption::Question { .. })
            | Some(model::PendingInterruption::Form { .. }) => Some("Awaiting your answer above…"),
            None => None,
        };
        if let Some(waiting) = waiting {
            waiting.to_owned()
        } else {
            placeholder_text(&self.backend.status())
        }
    }
}

/// What the header's agent chip, the empty transcript and the composer's hint follow.
#[derive(PartialEq)]
struct AgentChip {
    driver: Driver,
    server: Option<String>,
    model: Option<String>,
    pending_model: Option<String>,
    effort: Option<String>,
    commands: Rc<[agent_core::event::AgentCommand]>,
}

/// The composer's hint for the thread's CURRENT agent: its name and the triggers it backs.
fn placeholder_text(status: &SessionStatus) -> String {
    // `@` works for every agent: the agent's own list (Claude) or the app's index of the folder.
    let mut tips = vec!["/ commands", "@ files"];
    if status
        .commands
        .iter()
        .any(|c| c.kind == agent_core::event::AgentCommandKind::Skill)
    {
        tips.push("$ skills");
    }
    format!(
        "Message {}  ·  {}",
        status.driver.info().label,
        tips.join("  ·  ")
    )
}

// ---------------------------------------------------------------------------------------------
// Plan / todos
// ---------------------------------------------------------------------------------------------

/// The pinned plan panel above the composer.
struct PlanPanel {
    revealer: gtk4::Revealer,
    title: gtk4::Label,
    steps: gtk4::Box,
}

fn step_glyph(s: StepStatus) -> (&'static str, &'static str) {
    match s {
        StepStatus::Pending => ("○", "step-pending"),
        StepStatus::InProgress => ("◐", "step-active"),
        StepStatus::Completed => ("✓", "step-done"),
    }
}

impl PlanPanel {
    fn new() -> Self {
        let title = cards::label("Plan", &["plan-title"]);
        title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        title.set_hexpand(true);
        let steps = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        steps.add_css_class("plan-steps");
        let card = cards::collapsible(
            "at-view-list-bullet-symbolic",
            &title,
            &steps,
            true,
            "the plan",
        )
        .card;
        let revealer = gtk4::Revealer::new();
        revealer.set_transition_type(gtk4::RevealerTransitionType::SlideUp);
        revealer.set_child(Some(&card));
        Self {
            revealer,
            title,
            steps,
        }
    }

    fn set(&self, plan: &[PlanStep]) {
        while let Some(c) = self.steps.first_child() {
            self.steps.remove(&c);
        }
        let done = plan
            .iter()
            .filter(|s| s.status == StepStatus::Completed)
            .count();
        let summary = format!("Plan  ·  {done} of {} done", plan.len());
        self.title.set_text(&summary);
        self.title.set_tooltip_text(Some(&summary));
        for step in plan {
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            row.add_css_class("plan-step");
            let (glyph, class) = step_glyph(step.status);
            row.add_css_class(class);
            row.append(&cards::label(glyph, &["step-glyph"]));
            let text = cards::content_label(&step.text, &["step-text"]);
            // WordChar: one unbreakable word of a step must not set the thread's width.
            cards::wrapping(&text);
            row.append(&text);
            self.steps.append(&row);
        }
        self.revealer.set_reveal_child(model::plan_is_active(plan));
    }
}

/// Why a saved prompt's `{branch}` was left to fill, as a toast; `None` when it was filled.
fn branch_note(head: &agent_kit::worktree::HeadBranch) -> Option<&'static str> {
    use agent_kit::worktree::HeadBranch;
    match head {
        HeadBranch::Branch(_) => None,
        HeadBranch::Detached => Some("{branch} is left to fill: HEAD is detached, on no branch"),
        HeadBranch::NotRepository => {
            Some("{branch} is left to fill: the thread's folder is not in a git repository")
        }
        HeadBranch::Unknown => Some("{branch} is left to fill: git could not say which branch"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use agent_core::event::Decision;

    pub(super) use crate::testutil::native_init;

    /// Saved prompts and a focused file, as the window would give them.
    struct StubPrompts {
        prompts: Vec<agent_core::saved_prompts::SavedPrompt>,
        focused: Option<String>,
    }

    impl PromptSource for StubPrompts {
        fn saved_prompts(
            &self,
            dir: Option<&std::path::Path>,
        ) -> Vec<agent_core::saved_prompts::SavedPrompt> {
            saved_prompts::offered(&self.prompts, builtins(), dir, str::to_owned)
                .into_iter()
                .cloned()
                .collect()
        }
        fn focused_file(&self) -> Option<String> {
            self.focused.clone()
        }
    }

    /// Every kind of transcript row, built as the transcript builds it, is a list item named
    /// by `row_label`: notices, dividers, errors, requests, quick replies and plans as much as
    /// messages and tools.
    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn every_kind_of_transcript_row_is_a_named_list_item() {
        use agent_core::event::{Decision, PlanStep, StepStatus, TurnState};
        use model::{Body, Item};
        let _ctx = native_init();
        let sink: cards::RowSink = std::rc::Rc::new(|_| {});
        let bodies = vec![
            Body::User {
                text: "Fix it".into(),
                queued: true,
                scheduled: false,
                attachments: Vec::new(),
            },
            Body::Assistant {
                text: "On it".into(),
                driver: Driver::Codex,
                streaming: false,
                images: Vec::new(),
            },
            Body::new_reasoning(),
            Body::Tool(model::Tool {
                kind: agent_core::event::ItemKind::Command,
                title: "cargo test".into(),
                input: None,
                input_text: String::new(),
                output: String::new(),
                error: None,
                status: model::ToolStatus::Completed,
                reported_model: None,
                images: Vec::new(),
            }),
            Body::Notice {
                text: "Heads up".into(),
                tone: model::Tone::Warning,
            },
            Body::Compaction {
                manual: true,
                before: 90_000,
                after: Some(12_000),
            },
            Body::TurnError {
                message: "boom".into(),
            },
            Body::Switch {
                driver: Driver::Claude,
                model: Some("opus".into()),
                agent_changed: true,
                returned: false,
            },
            Body::Approval(model::Approval {
                request: "a1".into(),
                tool: "Bash".into(),
                title: Some("Run cargo test".into()),
                input: serde_json::Value::Null,
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                state: model::ApprovalState::Pending,
                remembers: None,
            }),
            Body::Question(model::QuestionCard {
                request: "q1".into(),
                questions: Vec::new(),
                state: model::QuestionState::Pending,
            }),
            Body::Form(model::FormCard {
                request: "f1".into(),
                server: "docs".into(),
                message: "Sign in".into(),
                form: agent_core::form::Form::Link {
                    url: "https://example.com/login".into(),
                },
                state: model::FormState::Pending,
                refused: false,
            }),
            Body::QuickReplies(model::QuickReplies {
                request: "reply:a2".into(),
                options: vec!["Yes".into(), "No".into()],
            }),
            Body::Plan {
                steps: vec![PlanStep {
                    text: "Build".into(),
                    status: StepStatus::InProgress,
                }],
                outcome: Some(TurnState::Interrupted),
            },
        ];
        for (n, body) in bodies.into_iter().enumerate() {
            let item = Item {
                id: format!("row-{n}"),
                body,
                expanded: false,
                parent: None,
                children: Vec::new(),
            };
            let row = cards::Row::build(&item, &sink);
            let widget = row.widget();
            let name = cards::row_label(&item.body);
            assert!(
                gtk4::test_accessible_has_role(&widget, gtk4::AccessibleRole::ListItem),
                "{name}: not a list item"
            );
            assert!(
                crate::testutil::has_accessible_label(&widget, &name),
                "{n}: not named {name:?}"
            );
        }
    }

    /// The transcript is a list a screen reader steps through: each message, step and request
    /// is a list item, named by its author or kind ("You", "Claude", "Tool: …"), and a reply
    /// streaming in or a tool at work is busy until it is done.
    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn transcript_rows_are_list_items_named_by_their_author() {
        use agent_core::event::{Envelope, Event, ItemKind, ItemStatus, StreamKind, TurnState};
        use cards::{row_busy, row_label};
        let ctx = native_init();
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let window = gtk4::Window::new();
        window.set_default_size(900, 700);
        window.set_child(Some(&view));
        window.present();
        view.replay(&demo::DemoBackend::script_envelopes());
        while ctx.iteration(false) {}
        let inner = view.inner().expect("inner");
        let (transcript, _, _) = view.region_widgets().expect("regions");
        let list = crate::testutil::descendants(&transcript)
            .into_iter()
            .find(|w| w.has_css_class("transcript"))
            .expect("the message list");
        assert!(gtk4::test_accessible_has_role(
            &list,
            gtk4::AccessibleRole::List
        ));

        let rows: Vec<(String, model::Body)> = {
            let model = inner.model.borrow();
            model
                .order()
                .iter()
                .filter_map(|id| model.get(id).map(|i| (id.clone(), i.body.clone())))
                .collect()
        };
        let mut nested = 0;
        let mut kinds = std::collections::HashSet::new();
        for (id, body) in &rows {
            let name = row_label(body);
            let Some(widget) = inner.transcript.with_row(id, cards::Row::widget) else {
                continue; // not built: outside the window of rows
            };
            assert!(
                crate::testutil::has_accessible_label(&widget, &name),
                "{id}: not named {name:?}"
            );
            assert!(
                crate::testutil::has_accessible_busy(&widget, row_busy(body)),
                "{name}: not busy={}",
                row_busy(body)
            );
            assert!(
                gtk4::test_accessible_has_role(&widget, gtk4::AccessibleRole::ListItem),
                "{name}: not a list item"
            );
            // A card's nested steps are list items: their container is a named list.
            if let Some(children) = inner
                .transcript
                .with_row(id, |row| row.children_box().cloned())
                .flatten()
            {
                nested += 1;
                assert!(
                    gtk4::test_accessible_has_role(&children, gtk4::AccessibleRole::List),
                    "{name}: its steps are not a list"
                );
                assert!(
                    crate::testutil::has_accessible_label(children.upcast_ref(), "Sub-agent steps"),
                    "{name}: its steps are not named"
                );
            }
            kinds.insert(name.split(':').next().unwrap_or_default().to_owned());
        }
        assert!(nested > 0, "no card with a steps container was built");
        for author in ["You", "Claude", "Tool"] {
            assert!(kinds.contains(author), "no row named {author}: {kinds:?}");
        }

        // What the row's widget says: its name and whether it is busy, as a screen reader
        // reads them.
        let says = |id: &str, name: &str, busy: bool| {
            while ctx.iteration(false) {}
            let widget = inner
                .transcript
                .with_row(id, cards::Row::widget)
                .unwrap_or_else(|| panic!("{id}: no row"));
            assert!(
                crate::testutil::has_accessible_label(&widget, name),
                "{id}: not named {name:?}"
            );
            assert!(
                crate::testutil::has_accessible_busy(&widget, busy),
                "{id}: not busy={busy}"
            );
        };
        // A reply streaming in and a running tool, in a turn of their own.
        let start = |reply: &str, tool: &str, input: Option<serde_json::Value>| {
            view.apply(&Envelope::new(Event::TurnStarted { model: None }));
            view.apply(&Envelope::item_started(
                reply,
                ItemKind::AssistantMessage,
                "",
                None,
                None,
            ));
            view.apply(&Envelope::delta(
                reply,
                StreamKind::Assistant,
                "Working on it",
            ));
            view.apply(&Envelope::item_started(
                tool,
                ItemKind::Command,
                "cargo test",
                input,
                None,
            ));
            says(reply, "Claude", true);
            says(tool, "Tool: cargo test", true);
        };

        // Done, neither is busy.
        start("live-reply", "live-tool", None);
        view.apply(&Envelope::item_completed(
            "live-reply",
            ItemStatus::Completed,
            None,
            None,
        ));
        view.apply(&Envelope::item_completed(
            "live-tool",
            ItemStatus::Completed,
            Some("ok"),
            None,
        ));
        says("live-reply", "Claude", false);
        says("live-tool", "Tool: cargo test", false);
        view.apply(&Envelope::turn_completed(TurnState::Completed, None));

        // Stopped, or failed, with neither finished: both settle, the tool shown interrupted.
        // A command run in the background outlives a failed turn and stays busy.
        let tool_status = |id: &str| match &inner.model.borrow().get(id).expect(id).body {
            model::Body::Tool(t) => t.status,
            other => panic!("{id}: {other:?}"),
        };
        for (n, state) in [TurnState::Interrupted, TurnState::Failed]
            .into_iter()
            .enumerate()
        {
            let (reply, tool, bg) = (format!("r{n}"), format!("t{n}"), format!("bg{n}"));
            start(&reply, &tool, None);
            view.apply(&Envelope::item_started(
                &bg,
                ItemKind::Command,
                "cargo build",
                Some(serde_json::json!({"command": "cargo build", "run_in_background": true})),
                None,
            ));
            view.apply(&Envelope::turn_completed(state, Some("boom")));
            says(&reply, "Claude", false);
            says(&tool, "Tool: cargo test", false);
            assert_eq!(tool_status(&tool), model::ToolStatus::Interrupted);
            says(&bg, "Tool: cargo build", true);
        }

        // The session exits mid-turn: nothing goes on, background work included.
        start("exit-reply", "exit-tool", None);
        view.apply(&Envelope::new(Event::SessionExited {
            code: Some(1),
            expected: false,
        }));
        says("exit-reply", "Claude", false);
        says("exit-tool", "Tool: cargo test", false);
        says("bg1", "Tool: cargo build", false);

        // Reasoning is done once the reply after it begins.
        view.apply(&Envelope::new(Event::TurnStarted { model: None }));
        view.apply(&Envelope::item_started(
            "think",
            ItemKind::Reasoning,
            "",
            None,
            None,
        ));
        view.apply(&Envelope::delta("think", StreamKind::Reasoning, "Hmm"));
        says("think", "Reasoning", true);
        view.apply(&Envelope::item_started(
            "answer",
            ItemKind::AssistantMessage,
            "",
            None,
            None,
        ));
        says("think", "Reasoning", false);
        says("answer", "Claude", true);
        view.apply(&Envelope::turn_completed(TurnState::Completed, None));
        says("answer", "Claude", false);
        window.destroy();
    }

    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn a_saved_prompt_fills_its_placeholders_from_the_thread() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let inner = view.inner().expect("inner");
        let prompt =
            |name: &str, body: &str, folder: Option<&str>| agent_core::saved_prompts::SavedPrompt {
                id: String::new(),
                name: name.into(),
                body: body.into(),
                folder: folder.map(str::to_owned),
            };
        view.set_prompt_source(Rc::new(StubPrompts {
            prompts: vec![
                prompt(
                    "review",
                    "Review {file} in {folder}: {selection} ({branch})",
                    None,
                ),
                prompt("here", "only in /w/app", Some("/w/app")),
                prompt("model", "never offered", None),
            ],
            focused: Some("src/lib.rs".into()),
        }));
        view.set_workspace(std::path::Path::new("/w/app"));

        // The typeahead lists them after `/`, under their own badge, never as a built-in.
        let trigger = agent_core::commands::detect_trigger("/", 1).expect("trigger");
        let items = ComposerHost::command_items(&*inner, &trigger);
        let saved: Vec<&str> = items
            .iter()
            .filter(|i| i.kind == agent_core::commands::CompletionKind::Saved)
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(saved, ["here", "review"]);

        // No `@path` in the draft: `{file}` is the diff panel's focused file. No transcript
        // selection: the composer's. `{branch}` has no value and stays to be filled.
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let r = ComposerHost::expand_saved(
            &*inner,
            "REVIEW",
            " and more",
            Some(&format!("the token {secret}")),
            None,
        )
        .expect("expanded");
        assert_eq!(
            r.text,
            "Review src/lib.rs in /w/app: the token ****6789 ({branch})"
        );
        assert_eq!(&r.text[r.unresolved[0].range.clone()], "{branch}");

        // An `@path` already in the draft wins over the panel's file.
        let r = ComposerHost::expand_saved(&*inner, "review", " see @src/main.rs", None, None)
            .expect("expanded");
        assert!(r
            .text
            .starts_with("Review src/main.rs in /w/app: {selection}"));

        // A selection over the cap is cut and said to be.
        let big = "line of text\n".repeat(2_000);
        let r =
            ComposerHost::expand_saved(&*inner, "review", "", Some(&big), None).expect("expanded");
        assert!(r.selection_cut);
        assert!(r.text.len() < agent_core::saved_prompts::SELECTION_MAX_BYTES + 100);

        // One unbroken run too long to keep: left to fill, and said to be.
        let run = "x".repeat(agent_core::saved_prompts::SELECTION_MAX_BYTES * 4 + 1);
        let r =
            ComposerHost::expand_saved(&*inner, "review", "", Some(&run), None).expect("expanded");
        assert!(r.selection_dropped && !r.selection_cut);
        assert!(r.text.contains("{selection}"));

        // A name no prompt has any more.
        assert!(ComposerHost::expand_saved(&*inner, "gone", "", None, None).is_none());
        assert!(ComposerHost::expand_saved(&*inner, "model", "", None, None).is_none());

        // `{branch}`: asked for only by a prompt that uses it, read in the thread's folder (a
        // folder outside any repository says so), and redacted like every value.
        assert!(ComposerHost::saved_branch_reader(&*inner, "here").is_none());
        let read = ComposerHost::saved_branch_reader(&*inner, "review").expect("a reader");
        assert_eq!(
            read(),
            agent_kit::worktree::HeadBranch::Unknown,
            "/w/app is not there"
        );
        let named = agent_kit::worktree::HeadBranch::Branch(format!("feat/{secret}"));
        let r = ComposerHost::expand_saved(&*inner, "review", "", None, Some(&named))
            .expect("expanded");
        assert!(r.text.ends_with("(feat/****6789)"), "the branch is masked");
        for left in [
            agent_kit::worktree::HeadBranch::Detached,
            agent_kit::worktree::HeadBranch::NotRepository,
            agent_kit::worktree::HeadBranch::Unknown,
        ] {
            let r = ComposerHost::expand_saved(&*inner, "review", "", None, Some(&left))
                .expect("expanded");
            assert!(r.text.ends_with("({branch})"));
            assert!(r
                .unresolved
                .iter()
                .any(|u| u.placeholder == agent_core::saved_prompts::Placeholder::Branch));
            assert!(branch_note(&left).is_some_and(|n| n.contains("left to fill")));
        }
        assert!(branch_note(&named).is_none());
    }

    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn a_branch_left_to_fill_says_why_in_a_toast() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let ctx = glib::MainContext::default();
        for (head, says) in [
            (
                agent_kit::worktree::HeadBranch::Detached,
                "HEAD is detached",
            ),
            (
                agent_kit::worktree::HeadBranch::NotRepository,
                "not in a git repository",
            ),
        ] {
            let view = ChatView::new(StubBackend::new(Driver::Claude));
            let inner = view.inner().expect("inner");
            view.set_prompt_source(Rc::new(StubPrompts {
                prompts: vec![agent_core::saved_prompts::SavedPrompt {
                    name: "rel".into(),
                    body: "Notes for {branch}".into(),
                    ..Default::default()
                }],
                focused: None,
            }));
            let r = ComposerHost::expand_saved(&*inner, "rel", "", None, Some(&head))
                .expect("expanded");
            assert_eq!(r.text, "Notes for {branch}");
            let overlay = view.toast_overlay().expect("the toast overlay");
            let shown = crate::testutil::pump_until(&ctx, 5, || {
                crate::testutil::label_texts(overlay.upcast_ref())
                    .iter()
                    .any(|t| t.contains("{branch} is left to fill") && t.contains(says))
            });
            assert!(shown, "a toast says why: {says}");
        }
    }

    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn the_transcript_selection_is_read_from_its_labels_and_code_blocks() {
        crate::testutil::gtk_init().expect("GTK init");
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let plain = gtk4::Label::new(Some("not selectable"));
        root.append(&plain);
        let nested = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let reply = gtk4::Label::new(Some("héllo wörld"));
        reply.set_selectable(true);
        nested.append(&reply);
        root.append(&nested);
        assert_eq!(transcript_selection(root.upcast_ref()), None);
        reply.select_region(6, 11);
        assert_eq!(
            transcript_selection(root.upcast_ref()).as_deref(),
            Some("wörld")
        );
        reply.select_region(0, 0);
        let code = gtk4::TextView::new();
        code.buffer().set_text("let x = 1;");
        let (start, end) = (
            code.buffer().iter_at_offset(4),
            code.buffer().iter_at_offset(5),
        );
        code.buffer().select_range(&start, &end);
        root.append(&code);
        assert_eq!(
            transcript_selection(root.upcast_ref()).as_deref(),
            Some("x")
        );
    }

    #[test]
    fn gauge_popover_actions_map_to_their_commands() {
        assert_eq!(
            meter_dispatch(MeterAction::Compact),
            MeterDispatch::Builtin(BuiltinAction::Compact)
        );
        assert_eq!(
            meter_dispatch(MeterAction::Continue),
            MeterDispatch::View(ViewAction::CompactByHandoff)
        );
        assert_eq!(
            meter_dispatch(MeterAction::Breakdown),
            MeterDispatch::Builtin(BuiltinAction::OpenContext)
        );
        for a in MeterAction::ALL {
            let _ = meter_dispatch(a);
        }
    }

    /// Iterates the main loop until `cond` holds; false after 5 s.
    pub(super) fn pump_until(ctx: &glib::MainContext, cond: impl Fn() -> bool) -> bool {
        crate::testutil::pump_until(ctx, 5, cond)
    }

    pub(super) fn status_of(driver: Driver) -> SessionStatus {
        SessionStatus {
            driver,
            model: None,
            pending_model: None,
            effort: None,
            mode: Mode::Ask,
            running_turn: false,
            alive: true,
            capabilities: agent_core::caps::Capabilities::of(driver),
            commands: Default::default(),
            images_refused: None,
            remote: false,
        }
    }

    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn a_delta_redraws_no_chip_and_a_status_change_still_reaches_it() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let mut status = status_of(Driver::Claude);
        status.commands = vec![agent_core::event::AgentCommand {
            name: "commit".into(),
            description: None,
            argument_hint: None,
            kind: agent_core::event::AgentCommandKind::Skill,
        }]
        .into();
        let backend = StubBackend::with_status(status);
        let view = ChatView::new(backend.clone());
        let inner = view.imp().inner.borrow().clone().expect("inner");
        let delta = Envelope::new(Event::ContentDelta {
            stream: agent_core::event::StreamKind::Assistant,
            text: "word ".into(),
        })
        .item("reply");
        inner.apply(&delta);
        let drawn = |inner: &Inner| {
            let chip = inner.shown_chip.borrow();
            let chip = chip.as_ref().expect("drawn");
            (chip.model.clone(), Rc::clone(&chip.commands))
        };
        let (model, commands) = drawn(&inner);
        assert_eq!(model, None);
        assert!(
            Rc::ptr_eq(&commands, &backend.status.borrow().commands),
            "the catalogue is shared, not copied"
        );
        let holders = Rc::strong_count(&commands);
        for _ in 0..20 {
            inner.apply(&delta);
        }
        assert_eq!(
            Rc::strong_count(&commands),
            holders,
            "no delta keeps a copy"
        );

        backend.status.borrow_mut().model = Some("sonnet".into());
        inner.apply(&delta);
        assert_eq!(drawn(&inner).0.as_deref(), Some("sonnet"));
    }

    #[test]
    fn hookless_agy_mode_change_asks_first() {
        for driver in Driver::ALL {
            let mut status = status_of(driver);
            status.mode = Mode::Plan;
            for running in [false, true] {
                status.running_turn = running;
                for hooked in [false, true] {
                    status.capabilities.live_approvals = hooked;
                    assert_eq!(
                        mode_change_asks_first(&status, Mode::AcceptEdits),
                        driver == Driver::Agy && running && !hooked
                    );
                    for unavailable_or_same in [Mode::Plan, Mode::Ask, Mode::Bypass] {
                        assert!(!mode_change_asks_first(&status, unavailable_or_same));
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn hookless_agy_mode_confirmation_cancel_changes_nothing() {
        use adw::prelude::AdwWindowExt;
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let backend = StubBackend::fixed(Driver::Agy);
        {
            let mut status = backend.status.borrow_mut();
            status.mode = Mode::Plan;
            status.running_turn = true;
            status.capabilities.live_approvals = false;
        }
        let view = ChatView::new(backend.clone());
        let window = adw::Window::new();
        window.set_content(Some(&view));
        window.present();
        let inner = view.imp().inner.borrow().clone().expect("inner");
        let actions = Rc::new(RefCell::new(Vec::new()));
        let log = actions.clone();
        view.connect_action(move |action| log.borrow_mut().push(action.clone()));
        assert!(!inner.set_mode(Mode::AcceptEdits, true));
        let dialog = window.visible_dialog().expect("confirmation");
        dialog.emit_by_name::<()>("response", &[&"cancel"]);
        assert_eq!(backend.status().mode, Mode::Plan);
        assert!(backend.status().running_turn);
        assert!(backend.modes.borrow().is_empty());
        assert!(actions.borrow().is_empty());
        window.close();
    }

    /// A review goes as one message: sent when the agent is idle, queued behind a running turn
    /// even for an agent that takes input mid-turn, and never read as a command.
    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn a_review_is_queued_behind_a_running_turn_and_never_steered() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let review = agent_core::review::compose(&[agent_core::review::ReviewComment {
            path: "src/a.rs".into(),
            side: agent_core::review::Side::New,
            start: 3,
            end: 4,
            quoted: vec!["+a".into(), "+b".into()],
            note: "Split this.".into(),
            located: agent_core::review::Located::Exact,
            checked: None,
        }])
        .text;
        for driver in Driver::ALL {
            let backend = StubBackend::fixed(driver);
            let view = ChatView::new(backend.clone());
            view.set_draft("half a message");
            assert_eq!(view.submit_review(&review), Ok(()));
            for live in [false, true] {
                {
                    let mut status = backend.status.borrow_mut();
                    status.running_turn = true;
                    status.capabilities.live_input = live;
                }
                assert_eq!(view.submit_review(&review), Ok(()));
            }
            assert_eq!(
                *backend.routes.borrow(),
                vec![
                    ("send", review.clone()),
                    ("queue", review.clone()),
                    ("queue", review.clone()),
                ],
                "{driver:?}: one message each time, never steered"
            );
            assert!(view.has_draft(), "the composer's own draft is left alone");
            assert!(view.submit_review("/model x").is_err());
            assert!(view.submit_review("  ").is_err());
            assert_eq!(backend.routes.borrow().len(), 3);
        }
    }

    /// A thread's file-change card takes a comment on lines of its diff: "Comment" follows the
    /// selection, header rows are refused with the reason, and the saved note goes to the window
    /// as the thread's review comment, naming the file, its lines and the repository the diff
    /// was taken in. The agent's own edit (no repository) and an approval's diff take none.
    #[test]
    #[ignore = "presents a window; run on a private display"]
    fn a_cards_comment_goes_to_the_threads_review() {
        use agent_core::event::ItemKind;
        use agent_kit::filediff::{Origin, Shown};
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let ctx = glib::MainContext::default();
        let text = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n\
                    --- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+x\n+y\n";
        let diffs = |root: Option<&str>| {
            Rc::new(FakeDiffs {
                asks: RefCell::default(),
                opened: RefCell::default(),
                in_editor: RefCell::default(),
                locations: RefCell::default(),
                reply: Ok(Shown {
                    text: text.to_owned(),
                    origin: Origin::Checkpoint,
                    omitted_lines: 0,
                    clipped: false,
                    files: vec!["src/a.rs".to_owned(), "new.rs".to_owned()],
                    root: root.map(Into::into),
                }),
            })
        };
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        let window = gtk4::Window::new();
        window.set_default_size(700, 800);
        window.set_child(Some(&view));
        window.present();
        assert!(crate::testutil::pump_until(&ctx, 5, || view.width() > 0));
        let actions: Rc<RefCell<Vec<ViewAction>>> = Rc::default();
        let log = Rc::clone(&actions);
        view.connect_action(move |a| log.borrow_mut().push(a.clone()));
        view.set_diff_source(diffs(Some("/w")));
        let sink = view.sink();
        let input = serde_json::json!({"file_path": "/w/new.rs", "content": "x\ny\n"});
        sink(&Envelope::item_started(
            "edit1",
            ItemKind::FileChange,
            "Write",
            Some(input.clone()),
            None,
        ));
        let inner = view.inner().expect("inner");
        let with_text = |id: &str, f: &dyn Fn(&difftext::DiffText) -> Option<gtk4::Popover>| {
            inner
                .transcript
                .with_row(id, |row| match row {
                    cards::Row::Tool(card) => f(card.diff_text()),
                    _ => None,
                })
                .flatten()
        };
        let button = |id: &str| {
            inner
                .transcript
                .with_row(id, |row| match row {
                    cards::Row::Tool(card) => Some(card.diff_text().comment_button()),
                    _ => None,
                })
                .flatten()
                .expect("a card")
        };
        inner.transcript.with_row("edit1", |row| {
            if let cards::Row::Tool(c) = row {
                c.click_view_diff();
            }
        });
        let (shown, on, tip) = button("edit1");
        assert!(shown, "the thread's own card takes comments");
        assert!(!on, "nothing selected yet");
        assert_eq!(tip.as_deref(), Some(difftext::SELECT_FIRST));
        with_text("edit1", &|t| {
            t.select_rows(10, 11);
            None
        });
        assert!(
            crate::testutil::pump_until(&ctx, 5, || button("edit1").1),
            "on once the diff is on screen with a selection"
        );

        // Header rows alone: the reason, and nothing for the window.
        with_text("edit1", &|t| {
            t.select_rows(7, 8);
            None
        });
        let refused = with_text("edit1", &|t| t.comment_on()).expect("a popover");
        assert_eq!(
            crate::testutil::label_texts(refused.upcast_ref()),
            vec!["Select changed or context lines".to_owned()]
        );
        refused.popdown();

        // The second file's two added lines.
        with_text("edit1", &|t| {
            t.select_rows(10, 11);
            None
        });
        let editor = with_text("edit1", &|t| t.comment_on()).expect("the editor");
        let root = editor.upcast::<gtk4::Widget>();
        let entry: gtk4::TextView = crate::testutil::find_first(&root).expect("an entry");
        entry.buffer().set_text("Name these.");
        crate::testutil::find_all::<gtk4::Button>(&root)
            .into_iter()
            .find(|b| b.label().as_deref() == Some("Save"))
            .expect("Save")
            .emit_clicked();
        let comment = actions
            .borrow()
            .iter()
            .find_map(|a| match a {
                ViewAction::ReviewComment(c) => Some(c.clone()),
                _ => None,
            })
            .expect("the comment reached the window");
        assert_eq!(comment.root, std::path::PathBuf::from("/w"));
        assert_eq!(comment.place.path, "new.rs");
        assert_eq!(
            (
                comment.place.span.side,
                comment.place.span.start,
                comment.place.span.end
            ),
            (agent_core::review::Side::New, 1, 2)
        );
        assert_eq!(comment.place.span.quoted, ["+x", "+y"]);
        assert_eq!(comment.note, "Name these.");

        // The agent's own account of its edit names no repository: no comment, and why.
        view.set_diff_source(diffs(None));
        sink(&Envelope::item_started(
            "edit2",
            ItemKind::FileChange,
            "Write",
            Some(input),
            None,
        ));
        inner.transcript.with_row("edit2", |row| {
            if let cards::Row::Tool(c) = row {
                c.click_view_diff();
            }
        });
        with_text("edit2", &|t| {
            t.select_rows(10, 11);
            None
        });
        assert!(crate::testutil::pump_until(&ctx, 5, || {
            button("edit2").2.as_deref() == Some(cards::AGENT_EDIT_NO_COMMENTS)
        }));
        assert!(!button("edit2").1);
        assert!(with_text("edit2", &|t| t.comment_on()).is_none());
        assert_eq!(
            actions
                .borrow()
                .iter()
                .filter(|a| matches!(a, ViewAction::ReviewComment(_)))
                .count(),
            1
        );
        window.close();
    }

    /// Transitions ease colour and opacity only: a transitioned size or spacing would relayout the
    /// transcript every frame and fight its stick-to-bottom. Every animation names a keyframes
    /// block that exists.
    #[test]
    fn motion_never_animates_layout() {
        // The value of every `property:` declaration, split into its comma-separated entries.
        let values = |property: &str| -> Vec<Vec<Vec<String>>> {
            let key = format!("{property}:");
            STYLE
                .match_indices(&key)
                // `transition:` must not also match inside `-transition:`-style longer names.
                .filter(|(at, _)| {
                    !STYLE[..*at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
                })
                .map(|(at, _)| {
                    let start = at + key.len();
                    let end = STYLE[start..].find(';').map_or(STYLE.len(), |e| start + e);
                    STYLE[start..end]
                        .split(',')
                        .map(|entry| entry.split_whitespace().map(str::to_owned).collect())
                        .collect()
                })
                .collect()
        };
        let mut eased = 0;
        for property in ["transition-property", "transition"] {
            for entries in values(property) {
                eased += 1;
                for entry in &entries {
                    let animated = entry.first().map(String::as_str).unwrap_or("");
                    assert!(
                        animated != "all"
                            && !["height", "width", "margin", "padding"]
                                .iter()
                                .any(|layout| animated.contains(layout)),
                        "{property} on layout: {entry:?}"
                    );
                }
            }
        }
        assert!(eased > 0, "hover and state changes ease");
        for property in ["animation", "animation-name"] {
            for entries in values(property) {
                for entry in &entries {
                    let name = entry.first().map(String::as_str).unwrap_or("");
                    assert!(
                        STYLE.contains(&format!("@keyframes {name} ")),
                        "{property}: no @keyframes {name}"
                    );
                }
            }
        }
    }

    /// Every custom-drawn button class has a keyboard focus ring in the stylesheet.
    #[test]
    fn custom_buttons_have_a_focus_ring() {
        for class in [
            ".card-header",
            ".reasoning-toggle",
            ".plan-toggle",
            ".option-button",
            ".agent-chip",
            ".subagent-button",
            ".usage-indicator",
            ".gauge",
            ".code-copy",
            ".section-more",
            ".jump-button",
            ".send-button",
        ] {
            assert!(
                STYLE.contains(&format!("{class}:focus-visible")),
                "{class} has no :focus-visible rule"
            );
        }
    }

    /// A button filled with a colour the focus ring may equal (the accent) draws its ring
    /// outside itself, on the surface around it, never inset on its own fill: in the chat's
    /// stylesheet and in the global one (main.rs), whose `button.suggested-action` fill reaches
    /// every dialog, popover and page. A ring covers a fill only when its selector is the
    /// fill's own or a wider one: one compound selector the fill's last compound includes
    /// (`button.suggested-action` covers `.chat-view button.suggested-action`, `.send-button`
    /// covers `button.send-button`; never the reverse).
    #[test]
    fn a_filled_button_rings_outside_its_fill() {
        // (selectors, body) of every rule in both stylesheets, comments dropped.
        let mut css = String::new();
        for sheet in [STYLE, crate::GLOBAL_CSS] {
            let mut rest = sheet;
            while let Some((before, after)) = rest.split_once("/*") {
                css.push_str(before);
                rest = after.split_once("*/").map_or("", |(_, tail)| tail);
            }
            css.push_str(rest);
        }
        let rules: Vec<(String, String)> = css
            .split('}')
            .filter_map(|rule| rule.split_once('{'))
            .map(|(sel, body)| (sel.trim().to_owned(), body.to_owned()))
            .collect();
        let filled: Vec<String> = rules
            .iter()
            .filter(|(sel, body)| {
                !sel.contains(':')
                    && (body.contains("background-color: @at_accent;")
                        || body.contains("background: @at_accent;"))
            })
            .flat_map(|(sel, _)| {
                sel.split(',')
                    .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                    .collect::<Vec<_>>()
            })
            .filter(|sel| sel.contains("button"))
            .collect();
        for wanted in ["button.send-button", "button.suggested-action"] {
            assert!(filled.iter().any(|s| s == wanted), "{wanted}: {filled:?}");
        }
        // A compound selector's element name (empty for any) and its classes.
        fn compound(sel: &str) -> (&str, std::collections::BTreeSet<&str>) {
            let mut parts = sel.split('.');
            let element = parts.next().unwrap_or_default();
            (element, parts.collect())
        }
        let covers = |ring: &str, fill: &str| {
            if ring == fill {
                return true;
            }
            if ring.contains(' ') {
                return false;
            }
            let last = fill.rsplit(' ').next().unwrap_or(fill);
            let ((ring_element, ring_classes), (fill_element, fill_classes)) =
                (compound(ring), compound(last));
            (ring_element.is_empty() || ring_element == fill_element)
                && ring_classes.is_subset(&fill_classes)
        };
        for fill in filled {
            // Every rule whose ring reaches the fill and places it (the bare `:focus-visible`
            // that only colours every ring places none).
            let offsets: Vec<&str> = rules
                .iter()
                .filter(|(sel, _)| {
                    sel.split(',').any(|s| {
                        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
                        s.strip_suffix(":focus-visible")
                            .is_some_and(|ring| !ring.is_empty() && covers(ring, &fill))
                    })
                })
                .filter_map(|(_, body)| {
                    body.split(';')
                        .find_map(|d| d.trim().strip_prefix("outline-offset:"))
                        .map(str::trim)
                })
                .collect();
            assert!(!offsets.is_empty(), "{fill}: no focus ring covers it");
            for offset in offsets {
                assert!(
                    !offset.starts_with('-') && offset != "0" && offset != "0px",
                    "{fill}: its ring is drawn on its own fill ({offset})"
                );
            }
        }
    }

    #[test]
    fn the_placeholder_names_the_current_agent_and_its_triggers() {
        let claude = placeholder_text(&status_of(Driver::Claude));
        assert!(claude.starts_with("Message Claude"), "{claude}");
        assert!(claude.contains("@ files"));
        let agy = placeholder_text(&status_of(Driver::Agy));
        assert!(agy.starts_with("Message Antigravity"), "{agy}");
        assert!(!agy.contains("Claude"));
        assert!(placeholder_text(&status_of(Driver::Codex)).starts_with("Message Codex"));
    }

    struct PendingInitSession {
        session: Rc<crate::chat::session::ChatSession>,
        store: Rc<agent_kit::store::Store>,
        thread: String,
        events: Rc<RefCell<Vec<Envelope>>>,
    }

    fn pending_init_session() -> PendingInitSession {
        let store = Rc::new(agent_kit::store::Store::open_in_memory().expect("store"));
        let thread = store.create_thread("/", None).expect("thread");
        let events = Rc::new(RefCell::new(Vec::new()));
        let received = events.clone();
        let session = crate::chat::session::ChatSession::new(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            crate::testutil::open_session("/bin/cat", Vec::new(), "/"),
            store.clone(),
            thread.clone(),
            Rc::new(move |env| received.borrow_mut().push(env.clone())),
        );
        PendingInitSession {
            session,
            store,
            thread,
            events,
        }
    }

    struct ControlLog {
        session: Rc<crate::chat::session::ChatSession>,
        asked: RefCell<Vec<Control>>,
    }

    impl ChatBackend for ControlLog {
        fn send_prompt(&self, text: &str) {
            self.session.send_prompt(text);
        }
        fn interrupt(&self) {
            self.session.interrupt();
        }
        fn respond_approval(&self, request: &str, decision: Decision) {
            self.session.respond_approval(request, decision);
        }
        fn answer_questions(
            &self,
            request: &str,
            answers: serde_json::Value,
            annotations: Option<serde_json::Value>,
        ) {
            self.session.answer_questions(request, answers, annotations);
        }
        fn switch(&self, driver: Driver, model: Option<String>, effort: Option<String>) {
            self.session.switch(driver, model, effort);
        }
        fn reload_session(&self) {
            self.session.reload_session();
        }
        fn set_mode(&self, mode: Mode) {
            self.session.set_mode(mode);
        }
        fn control(&self, control: Control) -> String {
            self.asked.borrow_mut().push(control.clone());
            self.session.control(control)
        }
        fn status(&self) -> SessionStatus {
            self.session.status()
        }
    }

    #[test]
    fn an_unacknowledged_initialize_is_answered_on_shutdown() {
        crate::testutil::in_loop(|_| {
            let fixture = pending_init_session();
            fixture.session.shutdown(false);
            let replies: Vec<_> = fixture
                .events
                .borrow()
                .iter()
                .filter_map(|env| {
                    if let Event::ControlResult { ok, error } = &env.event {
                        Some((env.request.clone(), ok.clone(), error.clone()))
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(
                replies,
                [(
                    Some("init-1".to_owned()),
                    None,
                    Some("agent exited".to_owned())
                )]
            );
            assert!(!fixture
                .store
                .events(&fixture.thread, None, 1000)
                .expect("events")
                .iter()
                .any(|(_, env)| matches!(env.event, Event::Error { .. })));
        });
    }

    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn a_crash_does_not_store_a_context_poll_error() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let context = glib::MainContext::default();
        let _guard = context.acquire().expect("main context");
        let fixture = pending_init_session();
        let backend = Rc::new(ControlLog {
            session: fixture.session.clone(),
            asked: RefCell::new(Vec::new()),
        });
        let view = ChatView::new(backend.clone());
        let inner = view.imp().inner.borrow().as_ref().expect("view").clone();
        // It was alive when the idle poll was scheduled, then died before the callback.
        inner.poll_context_soon();
        fixture.session.shutdown(false);
        let before = fixture
            .store
            .events(&fixture.thread, None, 1000)
            .expect("events")
            .len();
        while context.pending() {
            context.iteration(false);
        }
        // Shutdown answers the unacknowledged initialize handshake; that is not a context poll.
        assert!(fixture.events.borrow().iter().any(|env| env.request.as_deref() == Some("init-1")
            && matches!(&env.event, Event::ControlResult { error: Some(error), .. } if error == "agent exited")));
        assert!(
            !backend
                .asked
                .borrow()
                .iter()
                .any(|control| matches!(control, Control::ContextUsage)),
            "the dead process was never polled for context"
        );
        let stored = fixture
            .store
            .events(&fixture.thread, None, 1000)
            .expect("events");
        assert!(
            !stored
                .iter()
                .any(|(_, env)| matches!(env.event, Event::Error { .. })),
            "a crash must not store a context-poll error"
        );
        assert_eq!(stored.len(), before);
    }

    /// A backend for view tests: it records what the view asks of it (prompts, controls with
    /// distinct request ids, approvals, forms, modes) and answers as the test sets it.
    pub(super) struct StubBackend {
        pub(super) status: RefCell<SessionStatus>,
        /// Prompts sent, queued or steered.
        pub(super) sent: RefCell<Vec<String>>,
        /// How each prompt went: `send`, `queue` or `steer`, with its text.
        pub(super) routes: RefCell<Vec<(&'static str, String)>>,
        pub(super) controls: RefCell<Vec<(String, Control)>>,
        pub(super) approvals: RefCell<Vec<(String, Decision)>>,
        pub(super) forms: RefCell<
            Vec<(
                String,
                agent_core::form::FormAction,
                Option<serde_json::Value>,
            )>,
        >,
        pub(super) modes: RefCell<Vec<Mode>>,
        /// Answer `false` to `respond_form`, as an adapter that refused it does.
        pub(super) refuse_form: Cell<bool>,
        /// A switch takes the new agent's status, as a session does.
        pub(super) switch_updates_status: Cell<bool>,
        /// Fail the test if questions are answered over the protocol.
        pub(super) panic_on_answer: Cell<bool>,
        /// What [`ChatBackend::launch_source`] says: the profile the process runs on.
        pub(super) source: RefCell<Option<String>>,
    }

    impl StubBackend {
        /// On `driver`; a switch changes its status.
        pub(super) fn new(driver: Driver) -> Rc<Self> {
            Self::with_status(status_of(driver))
        }

        /// With `status`; a switch changes it.
        pub(super) fn with_status(status: SessionStatus) -> Rc<Self> {
            Rc::new(Self {
                status: RefCell::new(status),
                sent: RefCell::default(),
                routes: RefCell::default(),
                controls: RefCell::default(),
                approvals: RefCell::default(),
                forms: RefCell::default(),
                modes: RefCell::default(),
                refuse_form: Cell::new(false),
                switch_updates_status: Cell::new(true),
                panic_on_answer: Cell::new(false),
                source: RefCell::new(None),
            })
        }

        /// On `driver` whatever is switched to.
        pub(super) fn fixed(driver: Driver) -> Rc<Self> {
            let backend = Self::new(driver);
            backend.switch_updates_status.set(false);
            backend
        }

        /// The request id of the first control `wanted` matches.
        pub(super) fn asked(&self, wanted: impl Fn(&Control) -> bool) -> Option<String> {
            self.controls
                .borrow()
                .iter()
                .find(|(_, c)| wanted(c))
                .map(|(id, _)| id.clone())
        }
    }

    impl ChatBackend for StubBackend {
        fn launch_source(&self) -> Option<String> {
            self.source.borrow().clone()
        }
        fn send_prompt(&self, text: &str) {
            self.sent.borrow_mut().push(text.to_owned());
            self.routes.borrow_mut().push(("send", text.to_owned()));
        }
        fn queue_prompt(&self, text: &str) {
            self.sent.borrow_mut().push(text.to_owned());
            self.routes.borrow_mut().push(("queue", text.to_owned()));
        }
        fn steer_prompt(&self, text: &str) {
            self.sent.borrow_mut().push(text.to_owned());
            self.routes.borrow_mut().push(("steer", text.to_owned()));
        }
        fn interrupt(&self) {}
        fn respond_approval(&self, request: &str, decision: Decision) {
            self.approvals
                .borrow_mut()
                .push((request.to_owned(), decision));
        }
        fn answer_questions(&self, _: &str, _: serde_json::Value, _: Option<serde_json::Value>) {
            assert!(
                !self.panic_on_answer.get(),
                "a reply question is answered by a prompt, never over the protocol"
            );
        }
        fn respond_form(
            &self,
            request: &str,
            action: agent_core::form::FormAction,
            content: Option<serde_json::Value>,
        ) -> bool {
            self.forms
                .borrow_mut()
                .push((request.to_owned(), action, content));
            !self.refuse_form.get()
        }
        fn switch(&self, driver: Driver, _: Option<String>, _: Option<String>) {
            if self.switch_updates_status.get() {
                *self.status.borrow_mut() = status_of(driver);
            }
        }
        fn reload_session(&self) {}
        fn set_mode(&self, mode: Mode) {
            self.modes.borrow_mut().push(mode);
        }
        fn control(&self, control: Control) -> String {
            let id = format!("ctl-{}", self.controls.borrow().len() + 1);
            self.controls.borrow_mut().push((id.clone(), control));
            id
        }
        fn status(&self) -> SessionStatus {
            self.status.borrow().clone()
        }
    }

    /// Completion arrives while the turn is still running; history stays inspectable after
    /// reopening and subsequent interrupted/failed plans never become completed.
    #[test]
    #[ignore = "presents a window; run on a private display"]
    fn completed_plans_retire_to_history_and_new_turns_start_fresh() {
        use agent_core::event::{Event, TurnState};

        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let context = glib::MainContext::default();
        let until = |condition: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !condition() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "native plan condition timed out"
                );
                context.iteration(false);
            }
        };
        let plan = |status| {
            Envelope::new(Event::PlanUpdated {
                steps: vec![PlanStep {
                    text: "Inspect the synthetic plan history".into(),
                    status,
                }],
            })
        };
        let finished = |state| Envelope::turn_completed(state, None);
        let backend = StubBackend::new(Driver::Codex);
        let view = ChatView::new(backend.clone());
        let window = gtk4::Window::new();
        window.set_default_size(560, 700);
        window.set_child(Some(&view));
        window.present();
        until(&|| view.width() > 0);
        let inner = view.inner().expect("built view");
        let history_id = |status: StepStatus| {
            let model = inner.model.borrow();
            model
                .order()
                .iter()
                .find(|id| {
                    matches!(&model.get(id).expect("item").body,
                        model::Body::Plan { steps, .. } if steps[0].status == status)
                })
                .cloned()
                .expect("plan history row")
        };
        let events = [
            Envelope::new(Event::TurnStarted { model: None }),
            plan(StepStatus::Pending),
            plan(StepStatus::InProgress),
            plan(StepStatus::Completed),
            finished(TurnState::Completed),
        ];
        view.apply(&events[0]);
        for event in &events[1..3] {
            view.apply(event);
            assert!(inner.plan.revealer.reveals_child());
        }
        view.apply(&events[3]);
        assert!(inner.model.borrow().running, "completion precedes turn end");
        assert!(
            !inner.plan.revealer.reveals_child(),
            "completed shelf retires immediately"
        );
        let completed = history_id(StepStatus::Completed);
        inner.row_event(RowEvent::Toggle {
            id: completed.clone(),
            expanded: true,
        });
        until(&|| {
            inner
                .transcript
                .with_row(&completed, |row| row.widget().height() > 0)
                == Some(true)
        });
        assert!(
            inner
                .model
                .borrow()
                .get(&completed)
                .expect("completed plan")
                .expanded
        );
        let history = inner
            .transcript
            .with_row(&completed, |row| match row {
                cards::Row::Plan { root, steps, .. } => Some((
                    root.is_expanded(),
                    root.label().map(|text| text.to_string()),
                    steps
                        .first_child()
                        .and_downcast::<gtk4::Label>()
                        .map(|label| label.text().to_string()),
                )),
                _ => None,
            })
            .flatten()
            .expect("inspectable plan row");
        assert!(history.0, "history expands to expose step details");
        assert_eq!(history.1.as_deref(), Some("Completed plan"));
        assert_eq!(
            history.2.as_deref(),
            Some("Completed: Inspect the synthetic plan history")
        );
        let expander = inner
            .transcript
            .with_row(&completed, |row| match row {
                cards::Row::Plan { root, .. } => Some(root.clone()),
                _ => None,
            })
            .flatten()
            .expect("plan expander");
        // Invoke the widget's own notification path as a user expansion does, outside the
        // transcript accessor's borrow; it must persist the choice without re-entering GTK.
        for expanded in [false, true] {
            expander.set_expanded(expanded);
            assert_eq!(
                inner.model.borrow().get(&completed).expect("plan").expanded,
                expanded
            );
        }
        view.apply(&events[4]);
        backend.status.borrow_mut().alive = false;
        view.replay(&events);
        assert!(
            !inner.plan.revealer.reveals_child(),
            "reopen keeps the shelf retired"
        );
        let completed = history_id(StepStatus::Completed);
        assert!(inner.transcript.with_row(&completed, |_| ()).is_some());
        backend.status.borrow_mut().alive = true;

        for state in [TurnState::Interrupted, TurnState::Failed] {
            view.apply(&Envelope::new(Event::TurnStarted { model: None }));
            assert!(
                !inner.plan.revealer.reveals_child(),
                "new turn has no stale shelf"
            );
            view.apply(&plan(StepStatus::InProgress));
            assert!(inner.plan.revealer.reveals_child());
            view.apply(&finished(state));
            assert!(
                !inner.plan.revealer.reveals_child(),
                "finished turn retires incomplete work"
            );
            let history_order = inner.model.borrow().order().to_vec();
            view.apply(&plan(StepStatus::Pending));
            assert!(
                !inner.plan.revealer.reveals_child(),
                "late update cannot reopen the shelf"
            );
            assert_eq!(
                inner.model.borrow().order(),
                history_order,
                "late update cannot add history"
            );
            assert!(matches!(
                &inner.model.borrow().get(&completed).expect("completed history").body,
                model::Body::Plan { steps, .. } if steps[0].status == StepStatus::Completed
            ));
            let model = inner.model.borrow();
            let last = model
                .order()
                .iter()
                .rev()
                .find_map(|id| match &model.get(id)?.body {
                    model::Body::Plan { steps, outcome } => Some((steps, outcome)),
                    _ => None,
                })
                .expect("latest plan history");
            assert_eq!(last.0[0].status, StepStatus::InProgress);
            assert_eq!(*last.1, Some(state));
        }
        window.close();
    }

    /// A thread stored mid-turn, reopened: replayed before its session starts (no live agent),
    /// it must show no phantom running turn, no answerable card and no background work.
    fn stale_replay_checks() {
        use agent_core::event::{
            BackgroundTask, BackgroundTaskKind, Event, ItemKind, ResponseCapability,
        };
        let mut dead = status_of(Driver::Claude);
        dead.alive = false;
        let view = ChatView::new(StubBackend::with_status(dead));
        view.replay(&[
            Envelope::new(Event::TurnStarted { model: None }),
            Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: serde_json::json!({"command": "ls"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("r1"),
            Envelope::item_started(
                "agent1",
                ItemKind::Subagent,
                "Agent",
                Some(serde_json::json!({"subagent_type": "Explore"})),
                None,
            ),
            Envelope::new(Event::BackgroundTasks {
                tasks: vec![BackgroundTask {
                    id: "t1".into(),
                    kind: BackgroundTaskKind::Agent,
                    description: Some("Explore".into()),
                    tool_use_id: Some("agent1".into()),
                }],
            }),
        ]);
        let inner = view.inner().expect("view");
        {
            let model = inner.model.borrow();
            assert!(!model.running, "no phantom running turn");
            assert!(model.background.is_empty(), "no stale background work");
            match &model.get("approval:r1").expect("card").body {
                model::Body::Approval(a) => {
                    assert_eq!(a.state, model::ApprovalState::Expired);
                }
                other => panic!("not an approval: {other:?}"),
            }
            match &model.get("agent1").expect("agent").body {
                model::Body::Tool(t) => assert_eq!(t.status, model::ToolStatus::Interrupted),
                other => panic!("not a tool: {other:?}"),
            }
        }
        assert!(!inner.header.running_shown());
        assert_eq!(inner.header.activity_shown().as_deref(), Some("Stopped"));
        assert!(!inner.composer.shows_stop());
        let card = inner
            .transcript
            .with_row("approval:r1", |row| match row {
                cards::Row::Approval(a) => Some(a.actionable()),
                _ => None,
            })
            .flatten()
            .expect("approval row");
        assert!(
            !card.0 && !card.1,
            "the stale card offers no buttons: {card:?}"
        );
        assert_eq!(
            inner.subagent_button.statuses(),
            ["stopped"],
            "the sub-agent is not listed as running"
        );
    }

    /// Live, your message and the first row after it fade in, and later rows just appear;
    /// opening the thread again (a replay) builds every row without an entrance.
    fn live_rows_make_an_entrance_and_replayed_rows_do_not() {
        use agent_core::event::ItemKind;
        let started = |id: &str, kind: ItemKind| Envelope::item_started(id, kind, "", None, None);
        let envs = [
            started("u1", ItemKind::UserMessage),
            started("t1", ItemKind::Command),
            started("t2", ItemKind::Command),
        ];
        let backend = StubBackend::new(Driver::Claude);
        let entering = |view: &ChatView, id: &str| {
            view.inner()
                .and_then(|i| {
                    i.transcript
                        .with_row(id, |r| r.widget().has_css_class("row-enter"))
                })
                .unwrap_or(false)
        };
        let live = ChatView::new(backend.clone());
        for env in &envs {
            live.apply(env);
        }
        assert!(entering(&live, "u1"), "your message fades in");
        assert!(entering(&live, "t1"), "so does the reply's first row");
        assert!(!entering(&live, "t2"), "the rest of the turn just appears");
        let replayed = ChatView::new(backend);
        replayed.replay(&envs);
        for id in ["u1", "t1", "t2"] {
            assert!(!entering(&replayed, id), "{id} replayed with an entrance");
        }
    }

    /// An approval's card sits right above the command it let run (whose card started first),
    /// so the command's result reads after "Allowed", not before it.
    fn approval_row_precedes_its_step() {
        use agent_core::event::{Event, ItemKind, ResponseCapability};
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        view.apply(&Envelope::item_started(
            "t1",
            ItemKind::Command,
            "Bash",
            Some(serde_json::json!({"command": "cargo test"})),
            None,
        ));
        view.apply(
            &Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: serde_json::json!({"command": "cargo test"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .item("t1")
            .request("r1"),
        );
        let inner = view.inner().expect("a built view");
        let step = inner
            .transcript
            .with_row("t1", |r| r.widget())
            .expect("the command's row");
        let next = inner
            .transcript
            .with_row("approval:r1", |r| r.widget().next_sibling())
            .flatten();
        assert_eq!(
            next.as_ref(),
            Some(&step),
            "the approval sits right above its step"
        );
    }

    /// The low-context offer: shown once when a reading first passes the warning point, never
    /// again for the same crossing, and again after a compaction brings it back under. It acts
    /// only on a press, through the popover's path, and never while a turn runs. The threshold
    /// applies as it is set; a reopened thread is not offered for history; the Local agent's
    /// offer says it is an estimate; agy (tokens used, no window) is never offered.
    fn context_offer_warns_once_and_acts_only_on_click() {
        use agent_core::context_meter::ContextWarning;
        let usage = |used: u64, max: Option<u64>, estimated: bool| {
            Envelope::new(Event::UsageUpdated {
                used,
                max,
                auto_compact_at: None,
                estimated,
            })
        };
        let claude = |used| usage(used, Some(200_000), false);
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend.clone());
        let emitted = Rc::new(RefCell::new(Vec::<ViewAction>::new()));
        view.connect_action({
            let emitted = emitted.clone();
            move |a| emitted.borrow_mut().push(a.clone())
        });

        view.apply(&claude(100_000));
        assert_eq!(view.context_offer(), None, "half full is not low");
        view.apply(&claude(160_000));
        let (text, buttons) = view.context_offer().expect("offered at the first crossing");
        assert!(text.contains("20% of the context window is left"), "{text}");
        assert!(text.contains("Nothing is sent until you choose."));
        assert_eq!(
            buttons,
            [
                ("Compact (Claude's /compact)".to_owned(), true),
                ("Continue in a new thread".to_owned(), true),
            ]
        );
        // Offering sends nothing and asks the window for nothing.
        assert!(backend.sent.borrow().is_empty());
        assert!(emitted.borrow().is_empty());
        // Further readings in the same crossing keep it current, never offer it again.
        view.apply(&claude(170_000));
        let (text, _) = view.context_offer().expect("still shown");
        assert!(text.contains("15% of the context window is left"), "{text}");
        view.press_context_offer(None);
        assert_eq!(view.context_offer(), None, "dismissed");
        view.apply(&claude(180_000));
        assert_eq!(view.context_offer(), None, "never twice for one crossing");
        assert!(backend.sent.borrow().is_empty());

        // A compaction brings it back under: the next crossing offers again.
        view.apply(&Envelope::new(Event::Compacted {
            manual: true,
            before: 180_000,
            after: Some(20_000),
        }));
        assert_eq!(view.context_offer(), None);
        view.apply(&claude(165_000));
        assert!(view.context_offer().is_some(), "a new crossing is offered");

        // While a turn runs both buttons are off and a press does nothing.
        backend.status.borrow_mut().running_turn = true;
        view.refresh_status();
        let (_, buttons) = view.context_offer().expect("still shown");
        assert!(buttons.iter().all(|(_, on)| !on), "{buttons:?}");
        view.press_context_offer(Some(MeterAction::Compact));
        view.press_context_offer(Some(MeterAction::Continue));
        assert!(backend.sent.borrow().is_empty());
        assert!(emitted.borrow().is_empty());
        assert!(view.context_offer().is_some(), "held, not lost");
        backend.status.borrow_mut().running_turn = false;
        view.refresh_status();
        // Compact is the agent's own command, sent only now that it was pressed.
        view.press_context_offer(Some(MeterAction::Compact));
        view.press_context_offer(Some(MeterAction::Compact));
        assert_eq!(
            *backend.sent.borrow(),
            ["/compact"],
            "one press, one /compact"
        );
        assert_eq!(view.context_offer(), None);
        assert!(!view
            .inner()
            .is_some_and(|i| i.context_offer.revealer.is_sensitive()));

        // Continue is the hand-off fork the popover's Continue asks for.
        view.apply(&Envelope::new(Event::Compacted {
            manual: true,
            before: 165_000,
            after: Some(10_000),
        }));
        view.apply(&claude(190_000));
        // Two presses in a row (the second while it slides away) are one hand-off.
        view.press_context_offer(Some(MeterAction::Continue));
        view.press_context_offer(Some(MeterAction::Continue));
        assert_eq!(*emitted.borrow(), [ViewAction::CompactByHandoff]);
        assert_eq!(backend.sent.borrow().len(), 1, "Continue sends no prompt");

        // The threshold applies as it is set: 90% takes down an offer at 82%, and the bar
        // follows; a reading past 90% is then a new crossing. "Never" takes the offer down.
        view.apply(&Envelope::new(Event::Compacted {
            manual: true,
            before: 190_000,
            after: Some(1_000),
        }));
        view.apply(&claude(164_000));
        assert!(view.context_offer().is_some());
        view.set_context_warning(ContextWarning::At90);
        assert_eq!(view.context_offer(), None, "82% is not low at 90%");
        let inner = view.inner().expect("a built view");
        assert_eq!(inner.header.level_warn_offset(), Some(0.9));
        view.apply(&claude(185_000));
        assert!(view.context_offer().is_some(), "crossed the new point");
        view.set_context_warning(ContextWarning::Off);
        assert_eq!(view.context_offer(), None, "off takes it down");
        view.apply(&Envelope::new(Event::Compacted {
            manual: true,
            before: 185_000,
            after: Some(1_000),
        }));
        view.apply(&claude(195_000));
        assert_eq!(view.context_offer(), None, "off never offers");
        // Turned back on past the point: the crossing it missed is not offered late.
        view.set_context_warning(ContextWarning::At60);
        assert_eq!(view.context_offer(), None);
        view.apply(&claude(196_000));
        assert_eq!(view.context_offer(), None);

        // A reopened thread is primed from its history, not offered for it.
        let reopened = ChatView::new(StubBackend::new(Driver::Claude));
        reopened.replay(&[claude(150_000), claude(170_000)]);
        assert_eq!(reopened.context_offer(), None);
        reopened.apply(&claude(175_000));
        assert_eq!(
            reopened.context_offer(),
            None,
            "history's crossing was its own"
        );

        // The Local agent: its window is the profile's budget, and its offer says so. It has
        // no native command, so the offer is Continue alone.
        let local = ChatView::new(StubBackend::new(Driver::Local));
        local.apply(&usage(28_000, Some(32_768), true));
        let (text, buttons) = local.context_offer().expect("offered");
        assert!(text.contains("this profile's context budget"), "{text}");
        assert!(text.contains("an estimate"), "{text}");
        assert_eq!(buttons, [("Continue in a new thread".to_owned(), true)]);
        let header = &local.inner().expect("a built view").header;
        assert!(header.gauge_text_shown().starts_with('~'));

        // Another profile on the same agent and model id (Local server A's 32k budget, then
        // server B's 8k): the old reading and its crossing go with the old process.
        let started = || {
            Envelope::new(Event::SessionStarted {
                native_id: "n".into(),
                model: Some("qwen3".into()),
                cwd: None,
            })
        };
        let moving_backend = StubBackend::new(Driver::Local);
        *moving_backend.source.borrow_mut() = Some("server-a".into());
        let moving = ChatView::new(moving_backend.clone());
        moving.apply(&started());
        moving.apply(&usage(28_000, Some(32_768), true));
        assert!(moving.context_offer().is_some(), "offered on server A");
        // The same process starting again (a resume) keeps it.
        moving.apply(&started());
        assert!(
            moving.context_offer().is_some(),
            "a restart on A keeps the reading"
        );
        assert!(moving
            .inner()
            .is_some_and(|i| i.model.borrow().gauge.is_some()));
        *moving_backend.source.borrow_mut() = Some("server-b".into());
        moving.apply(&started());
        assert!(
            moving
                .inner()
                .is_some_and(|i| i.model.borrow().gauge.is_none()),
            "server A's reading is gone"
        );
        assert_eq!(moving.context_offer(), None);
        // Re-armed: B's first crossing is offered.
        moving.apply(&usage(7_500, Some(8_192), true));
        assert!(
            moving.context_offer().is_some(),
            "server B's crossing is its own"
        );

        // agy: tokens used and no window. No percentage, so never an offer.
        let agy_backend = StubBackend::new(Driver::Agy);
        let agy = ChatView::new(agy_backend.clone());
        for used in [100_000, 900_000, 2_000_000] {
            agy.apply(&usage(used, None, false));
            assert_eq!(agy.context_offer(), None);
        }
        assert_eq!(
            agy.inner().expect("a built view").header.gauge_text_shown(),
            "context ?"
        );
        assert!(agy_backend.sent.borrow().is_empty());
    }

    /// The dots above the composer show while a turn runs, name the agent, and go when it ends.
    fn thinking_strip_follows_the_turn() {
        use agent_core::event::{Event, TurnState};
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend.clone());
        let inner = view.inner().expect("a built view");
        assert_eq!(inner.thinking.shown(), None, "a new thread shows nothing");
        // The empty transcript's dots light the thread's agent, and follow a switch.
        assert_eq!(inner.transcript.empty_lead().as_deref(), Some("claude"));
        backend.switch(Driver::Codex, None, None);
        view.sink()(&Envelope::new(Event::ModelChanged {
            model: "gpt-5-codex".into(),
        }));
        assert_eq!(inner.transcript.empty_lead().as_deref(), Some("codex"));
        backend.switch(Driver::Claude, None, None);
        view.sink()(&Envelope::new(Event::ModelChanged {
            model: "opus".into(),
        }));
        view.apply(&Envelope::new(Event::TurnStarted { model: None }));
        assert_eq!(
            inner.thinking.shown().as_deref(),
            Some("Claude is working…")
        );
        // The agent at work leads the wave; the others keep it company, dimmed.
        assert_eq!(
            inner.thinking.dot_states(),
            ["lead", "dimmed", "dimmed", "dimmed"]
        );
        view.apply(&Envelope::turn_completed(TurnState::Completed, None));
        assert_eq!(inner.thinking.shown(), None, "gone once the turn ends");
    }

    fn model_chip_follows_pending_acceptance_and_rejection() {
        let mut status = status_of(Driver::Claude);
        status.model = Some("sonnet".into());
        let backend = StubBackend::with_status(status);
        let view = ChatView::new(backend.clone());
        let chip = view.inner().expect("view").header.chip.clone();
        let tooltip = || chip.tooltip_text().expect("model tooltip").to_string();
        view.sink()(&Envelope::new(Event::ModelChanged {
            model: "sonnet".into(),
        }));
        assert_eq!(
            tooltip(),
            "Claude · sonnet · Switch model or agent in this thread; stops the current turn (/model)"
        );

        backend.status.borrow_mut().pending_model = Some("opus".into());
        view.sink()(&Envelope::new(Event::ModelChangeRequested {
            model: "opus".into(),
        }));
        assert_eq!(
            tooltip(),
            "Claude · sonnet → opus (pending) · Switch model or agent in this thread; stops the current turn (/model)"
        );
        assert!(chip.has_css_class("pending"), "a pending switch pulses");
        {
            let mut status = backend.status.borrow_mut();
            status.model = Some("opus".into());
            status.pending_model = None;
            status.effort = Some("high".into());
        }
        view.sink()(&Envelope::new(Event::ModelChanged {
            model: "opus".into(),
        }));
        assert_eq!(
            tooltip(),
            "Claude · opus · high · Switch model or agent in this thread; stops the current turn (/model)",
            "the chip names the effort, which has no other place to show"
        );
        assert!(!chip.has_css_class("pending"), "a settled switch rests");

        backend.status.borrow_mut().effort = None;
        backend.status.borrow_mut().pending_model = Some("unavailable".into());
        view.sink()(&Envelope::new(Event::ModelChangeRequested {
            model: "unavailable".into(),
        }));
        assert!(tooltip().contains("opus → unavailable (pending)"));
        backend.status.borrow_mut().pending_model = None;
        view.sink()(&Envelope::new(Event::ModelChangeFailed {
            model: "unavailable".into(),
            message: "Model is unavailable".into(),
        }));
        assert_eq!(
            tooltip(),
            "Claude · opus · Switch model or agent in this thread; stops the current turn (/model)"
        );

        // The reducer still remembers Claude's model while the replacement provider starts.
        // A pending Codex selection must not make that old model look like a Codex model.
        {
            let mut status = backend.status.borrow_mut();
            *status = status_of(Driver::Codex);
            status.pending_model = Some("gpt-5-codex".into());
        }
        view.sink()(&Envelope::new(Event::ModelChangeRequested {
            model: "gpt-5-codex".into(),
        }));
        assert_eq!(
            tooltip(),
            "Codex · gpt-5-codex (pending) · Switch model or agent in this thread; stops the current turn (/model)"
        );
        {
            let mut status = backend.status.borrow_mut();
            status.model = Some("gpt-5-codex".into());
            status.pending_model = None;
        }
        view.sink()(&Envelope::new(Event::ModelChanged {
            model: "gpt-5-codex".into(),
        }));
        assert_eq!(
            tooltip(),
            "Codex · gpt-5-codex · Switch model or agent in this thread; stops the current turn (/model)"
        );
    }

    /// The whole view, header (usage meter, sub-agent counter), shelves and the demo
    /// transcript: no selectable label sits in a button or other click target.
    fn whole_view_has_no_dead_click_targets() {
        let backend = demo::demo_backend();
        let view = ChatView::new(backend.clone());
        backend.connect(view.sink());
        view.set_account_status(demo::demo_account_status());
        view.replay(&demo::DemoBackend::script_envelopes());
        let problems = crate::testutil::selectable_labels_in_click_targets(view.upcast_ref());
        assert!(problems.is_empty(), "dead click targets: {problems:#?}");
        let missing = crate::testutil::blocks_without_copy(view.upcast_ref());
        assert!(missing.is_empty(), "blocks with no Copy: {missing:#?}");
        // 4.5: every button is named for assistive tech and is a usable target.
        let problems = crate::testutil::button_problems(view.upcast_ref(), 24);
        assert!(problems.is_empty(), "button problems: {problems:#?}");
        // The walk saw the targets it guards.
        let all = crate::testutil::descendants(view.upcast_ref());
        let text = |t: &str| {
            all.iter()
                .filter_map(|w| w.downcast_ref::<gtk4::Label>())
                .any(|l| l.text().contains(t))
        };
        assert!(
            text("Thought") || text("Thinking"),
            "reasoning toggle built"
        );
    }

    /// Forms and permission requests through the whole view: the shelf, the thread's status,
    /// the composer's hint, the answer reaching the backend, and the "Extra access" chip.
    pub(crate) fn requests_ui_checks() {
        use agent_core::form::{FieldInput, Form, FormAction, FormField};
        use serde_json::json;

        let backend = StubBackend::fixed(Driver::Codex);
        let view = ChatView::new(backend.clone());
        let inner = view.inner().expect("inner");
        let hint = || inner.composer.placeholder_text();
        let form_row = |id: &str| {
            inner.transcript.with_row(id, |row| match row {
                cards::Row::Form(card) => Some((card.entry(0), card.status(), card.buttons())),
                _ => None,
            })
        };

        view.apply(
            &Envelope::new(Event::FormRequested {
                server: "github".into(),
                message: "Which repo?".into(),
                form: Form::Fields {
                    fields: vec![FormField {
                        name: "repo_name".into(),
                        title: None,
                        description: None,
                        required: true,
                        input: FieldInput::Text {
                            format: None,
                            min_length: None,
                            max_length: None,
                            default: None,
                        },
                    }],
                },
            })
            .request("f"),
        );
        assert!(
            inner.interruption.revealer.reveals_child(),
            "a form is a shelf entry"
        );
        assert_eq!(
            inner.header.activity_shown().as_deref(),
            Some("Needs your answer")
        );
        assert!(hint().starts_with("Awaiting your answer"), "{}", hint());
        let (entry, status, buttons) = form_row("form:f").flatten().expect("form card");
        assert_eq!(status, "Fill in Repo name");
        assert_eq!(buttons, ["Submit", "Decline"]);
        let entry = entry.expect("entry");
        entry.emit_activate();
        assert!(backend.forms.borrow().is_empty(), "invalid: nothing sent");
        entry.set_text("octo");
        // An answer the adapter refuses must not strand the card at "Sending…".
        backend.refuse_form.set(true);
        entry.emit_activate();
        let ctx = glib::MainContext::default();
        while ctx.iteration(false) {}
        assert_eq!(backend.forms.borrow().len(), 1, "it was tried");
        let refusal = inner
            .transcript
            .with_row("form:f", |row| match row {
                cards::Row::Form(card) => Some((card.refusal(), card.buttons())),
                _ => None,
            })
            .flatten()
            .expect("form card");
        assert_eq!(
            refusal.0.as_deref(),
            Some("Codex did not accept that answer. Try again, or decline.")
        );
        assert_eq!(refusal.1, ["Submit", "Decline"], "answerable again");
        assert!(
            inner.interruption.revealer.reveals_child(),
            "still waiting on the user"
        );
        backend.refuse_form.set(false);
        entry.emit_activate();
        assert_eq!(
            backend.forms.borrow()[1],
            (
                "f".to_owned(),
                FormAction::Accept,
                Some(json!({"repo_name": "octo"}))
            )
        );
        assert!(
            !inner.interruption.revealer.reveals_child(),
            "answered: the shelf lets go"
        );
        view.apply(
            &Envelope::new(Event::FormResolved {
                action: FormAction::Accept,
            })
            .request("f"),
        );
        let ctx = glib::MainContext::default();
        while ctx.iteration(false) {}
        let (_, status, buttons) = form_row("form:f").flatten().expect("form card");
        assert_eq!((status.as_str(), buttons.len()), ("Submitted", 0));
        assert!(hint().starts_with("Message Codex"), "{}", hint());

        // A permission request answered for the session: one click, no rule, and a chip.
        view.apply(
            &Envelope::new(Event::ApprovalRequested {
                tool: "codex_permissions".into(),
                title: Some("Codex asks to write to 1 place".into()),
                input: json!({
                    "cwd": "/w", "reason": null, "renderable": true,
                    "entries": [{"access": "write", "target": {"kind": "path", "path": "/w/out"}}],
                    "network": null, "session_allowed": true, "warning": null, "requested": {}
                }),
                reason: None,
                options: vec![
                    Decision::Allow,
                    Decision::AllowForSession,
                    Decision::Deny,
                    Decision::Cancel,
                ],
                response: agent_core::event::ResponseCapability::Live,
                remembers: None,
            })
            .request("p"),
        );
        assert!(
            inner.header.extra_access_shown().is_none(),
            "nothing granted yet"
        );
        assert!(!interruption::placed(&inner.interruption.allow_btn));
        let pressed = inner.transcript.with_row("approval:p", |row| match row {
            cards::Row::Approval(card) => Some(card.press("Allow for this session")),
            _ => None,
        });
        assert_eq!(pressed, Some(Some(true)));
        assert_eq!(
            *backend.approvals.borrow(),
            [("p".to_owned(), Decision::AllowForSession)]
        );
        view.apply(
            &Envelope::new(Event::ApprovalResolved {
                decision: Decision::AllowForSession,
            })
            .request("p"),
        );
        let (list, tip) = inner.header.extra_access_shown().expect("the chip shows");
        assert_eq!(list, "Write: /w/out");
        assert!(tip.contains("Write: /w/out"), "{tip}");
        view.apply(&Envelope::new(Event::SessionStarted {
            native_id: "n2".into(),
            model: None,
            cwd: None,
        }));
        assert!(
            inner.header.extra_access_shown().is_none(),
            "a new Codex process forgets the grant"
        );
    }

    /// GTK checks, run from the window test (GTK belongs to the one thread that initialised it).
    /// Ctrl+Shift+A: every sub-agent card opens when any is closed, then all close; a thread
    /// with none lets the key through.
    fn all_subagent_cards_toggle_together() {
        use agent_core::event::ItemKind;
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let inner = view.inner().expect("view");
        assert!(
            !inner.toggle_all_subagents(),
            "no sub-agents: the key goes through"
        );
        let agent = |id: &str| {
            Envelope::item_started(
                id,
                ItemKind::Subagent,
                "Agent",
                Some(serde_json::json!({"subagent_type": "Explore"})),
                None,
            )
        };
        view.replay(&[agent("a1"), agent("a2")]);
        let expanded = |inner: &Inner| {
            let model = inner.model.borrow();
            ["a1", "a2"].map(|id| model.get(id).is_some_and(|i| i.expanded))
        };
        // Sub-agent cards start open: the first press closes them all, the next opens them all.
        assert_eq!(expanded(&inner), [true, true]);
        assert!(inner.toggle_all_subagents());
        assert_eq!(expanded(&inner), [false, false], "all closed");
        assert!(inner.toggle_all_subagents());
        assert_eq!(expanded(&inner), [true, true], "all open again");
        // Mixed: one closed by hand, so the key opens the rest rather than closing the open one.
        inner.row_event(RowEvent::Toggle {
            id: "a1".into(),
            expanded: false,
        });
        assert!(inner.toggle_all_subagents());
        assert_eq!(expanded(&inner), [true, true], "any closed: open all");
    }

    /// A replay builds the newest rows at once and the rest of the window on idle, around a row
    /// streamed in meanwhile; jumping to a row not built yet builds the window first.
    fn replay_fills_the_window_in_steps() {
        use agent_core::event::ItemKind;
        use transcript::{FIRST_PAINT, WINDOW};
        let step = |id: &str| {
            Envelope::item_started(id, ItemKind::Command, format!("echo {id}"), None, None)
        };
        let history: Vec<Envelope> = (0..WINDOW + 50).map(|i| step(&format!("s{i}"))).collect();
        let pump = || {
            let ctx = glib::MainContext::default();
            while ctx.iteration(false) {}
        };

        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let inner = view.inner().expect("view");
        view.replay(&history);
        assert_eq!(inner.transcript.materialised(), FIRST_PAINT);
        view.apply(&step("live"));
        pump();
        assert_eq!(inner.transcript.materialised(), WINDOW, "the window filled");
        let built = |id: &str| inner.transcript.with_row(id, |_| ()).is_some();
        assert!(
            built("live") && built("s51"),
            "the newest window, live row included"
        );
        assert!(!built("s50"), "nothing older than the window");

        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let inner = view.inner().expect("view");
        view.replay(&history);
        inner.transcript.scroll_to_card("s60");
        assert!(
            inner.transcript.with_row("s60", |_| ()).is_some(),
            "a jump builds the rest of the window first"
        );
        assert_eq!(inner.transcript.materialised(), WINDOW);
        pump();
        assert_eq!(
            inner.transcript.materialised(),
            WINDOW,
            "and the fill is over"
        );

        // A reset while a fill is pending cancels it and starts over; a view dropped mid-fill
        // leaves nothing behind that runs.
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let inner = view.inner().expect("view");
        view.replay(&history);
        inner.transcript.reset(&inner.model.borrow());
        assert_eq!(inner.transcript.materialised(), FIRST_PAINT);
        pump();
        assert_eq!(inner.transcript.materialised(), WINDOW);
        let dropped = ChatView::new(StubBackend::new(Driver::Claude));
        dropped.replay(&history);
        drop(dropped);
        pump();
    }

    /// A jump to a card the fill has not built yet lands on it once it is laid out, and the
    /// fill's "keep my place" does not move the view away afterwards. Run on a private display.
    #[test]
    #[ignore = "presents a window; run on a private display"]
    fn a_jump_to_an_unbuilt_card_lands_on_it() {
        use agent_core::event::ItemKind;
        let ctx = crate::testutil::native_init();
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let window = gtk4::Window::new();
        window.set_default_size(560, 460);
        window.set_child(Some(&view));
        window.present();
        let inner = view.inner().expect("view");
        let history: Vec<Envelope> = (0..transcript::WINDOW + 50)
            .map(|i| {
                Envelope::item_started(
                    format!("s{i}"),
                    ItemKind::Command,
                    format!("echo s{i}"),
                    None,
                    None,
                )
            })
            .collect();
        view.replay(&history);
        assert!(
            inner.transcript.with_row("s60", |_| ()).is_none(),
            "s60 is in the window but not built yet"
        );
        inner.transcript.scroll_to_card("s60");
        let top = || {
            inner
                .transcript
                .row_bounds_in_viewport("s60")
                .map(|(bounds, _)| bounds.y())
        };
        let pump_for = |ms: u64| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < until {
                while ctx.iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        };
        let landed = |y: Option<f32>| y.is_some_and(|y| (0.0..=120.0).contains(&y));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !landed(top()) && std::time::Instant::now() < deadline {
            pump_for(50);
        }
        let first = top();
        // Several more frames: nothing (the fill's anchor above all) throws the view elsewhere.
        pump_for(3_000);
        let after = top();
        eprintln!("s60 top: on landing {first:?}, 3 s later {after:?}");
        window.destroy();
        assert!(landed(first), "the jump never showed s60: {first:?}");
        assert!(landed(after), "the view moved off s60: {after:?}");
    }

    /// The model picker in a real window (a libadwaita one, so the dialog sits in its host).
    fn escape_closes_the_model_picker() {
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        let window = adw::Window::new();
        window.set_default_size(560, 700);
        adw::prelude::AdwWindowExt::set_content(&window, Some(&view));
        window.present();
        let context = glib::MainContext::default();
        assert!(crate::testutil::pump_until(&context, 5, || view.is_mapped()));
        let ctx = view
            .inner()
            .and_then(|i| i.panel_ctx())
            .expect("a built view");
        panels::tests::escape_in_the_pickers_search_closes_it(&ctx);
        window.destroy();
    }

    /// Live appends keep the rows built (nested ones included) within the budget while following,
    /// after a jump left the bottom, and after coming back; a jump to a step not built (evicted
    /// with its card, or under a card's cap) builds it and lands on it; "earlier steps" builds
    /// the rest of a card and keeps focus; a focused row is never evicted.
    pub(crate) fn live_append_keeps_the_window_bounded() {
        use agent_core::event::{ItemKind, ItemStatus};
        use transcript::{CHILD_CAP, ROW_BUDGET};
        let ctx = glib::MainContext::default();
        let pump = || while ctx.iteration(false) {};
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let window = gtk4::Window::new();
        window.set_default_size(700, 600);
        window.set_child(Some(&view));
        window.present();
        let inner = view.inner().expect("view");
        let t = &inner.transcript;
        let step = |id: &str, parent: Option<&str>| {
            view.apply(&Envelope::item_started(
                id,
                ItemKind::Command,
                format!("echo {id}"),
                None,
                parent,
            ));
            view.apply(&Envelope::item_completed(
                id,
                ItemStatus::Completed,
                Some("ok"),
                None,
            ));
        };
        let built = |id: &str| t.with_row(id, |_| ()).is_some();
        // Twelve sub-agents of 100 steps each, with plain steps between them, all live.
        for a in 0..12 {
            let agent = format!("a{a}");
            view.apply(&Envelope::item_started(
                &agent,
                ItemKind::Subagent,
                "Agent",
                None,
                None,
            ));
            for c in 0..100 {
                step(&format!("{agent}-c{c}"), Some(&agent));
                assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
            }
            view.apply(&Envelope::item_completed(
                &agent,
                ItemStatus::Completed,
                None,
                None,
            ));
            for s in 0..20 {
                step(&format!("{agent}-s{s}"), None);
            }
            pump();
            assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
        }
        assert!(!built("a0"), "the oldest card went with the budget");
        assert!(built("a11-c99") && built(&format!("a11-c{}", 100 - CHILD_CAP)));
        assert!(
            !built(&format!("a11-c{}", 99 - CHILD_CAP)),
            "a card builds its newest"
        );
        let (count, _) = t.earlier_of("a11").expect("an earlier-steps button");
        assert_eq!(count, 100 - CHILD_CAP);

        // A jump leaves the bottom; what arrives meanwhile stays within the budget.
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            t.row_bounds_in_viewport("a11-s19")
                .is_some_and(|(b, _)| b.height() > 0.0)
        }));
        t.scroll_to_card("a11-s0");
        for s in 0..300 {
            step(&format!("late-{s}"), None);
        }
        pump();
        assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
        assert!(t.tail_len() > 0 && t.jump_shown(), "the rest waits below");
        assert!(built("a11-s0"), "the view kept what it showed");
        // Back to the end: the newest rows are built, and the window is bounded again.
        view.scroll_to_end();
        pump();
        assert!(built("late-299") && t.tail_len() == 0);
        assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());

        // A jump to a step of an evicted card builds it and lands on it.
        assert!(!built("a0-c99"));
        t.scroll_to_card("a0-c99");
        assert!(built("a0-c99"), "the jump built what it needs");
        let landed = || {
            t.row_bounds_in_viewport("a0-c99")
                .is_some_and(|(b, _)| (0.0..=160.0).contains(&b.y()))
        };
        assert!(
            crate::testutil::pump_until(&ctx, 10, landed),
            "the jump never showed the step: {}",
            t.scroll_debug()
        );
        // A step under a built card's cap: built from it on, the button counting the rest.
        assert!(!built("a0-c3"));
        t.scroll_to_card("a0-c3");
        assert!(built("a0-c3") && built("a0-c59"));
        assert_eq!(t.earlier_of("a0").map(|(n, _)| n), Some(3));
        // "3 earlier steps" builds the rest, and focus moves to the first of them.
        let (_, button) = t.earlier_of("a0").expect("the button");
        assert_eq!(button.label().as_deref(), Some("3 earlier steps"));
        assert!(button.grab_focus());
        button.emit_clicked();
        assert!(built("a0-c0") && t.earlier_of("a0").is_none());
        let focus = gtk4::prelude::RootExt::focus(&window).expect("focus stays in the window");
        let first = t.with_row("a0-c0", |r| r.widget()).expect("built");
        assert!(
            focus.is_ancestor(&first),
            "focus moved to the first earlier step"
        );

        // A focused row is never evicted, however much arrives while following.
        view.scroll_to_end();
        for s in 0..400 {
            step(&format!("later-{s}"), None);
        }
        pump();
        assert!(built("a0-c0"), "the focused row stays");
        assert_eq!(
            gtk4::prelude::RootExt::focus(&window).as_ref(),
            Some(&focus),
            "and keeps focus"
        );
        assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
        assert!(!built("a1"), "the rows after it still go");
        window.destroy();
    }

    /// A live view in a presented window, and a helper that applies one finished step.
    fn live_window() -> (ChatView, gtk4::Window, Rc<Inner>) {
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let window = gtk4::Window::new();
        window.set_default_size(700, 600);
        window.set_child(Some(&view));
        window.present();
        let inner = view.inner().expect("view");
        (view, window, inner)
    }

    fn live_step(view: &ChatView, id: &str, parent: Option<&str>) {
        use agent_core::event::{ItemKind, ItemStatus};
        view.apply(&Envelope::item_started(
            id,
            ItemKind::Command,
            format!("echo {id}"),
            None,
            parent,
        ));
        view.apply(&Envelope::item_completed(
            id,
            ItemStatus::Completed,
            Some("ok"),
            None,
        ));
    }

    /// The first text field inside `widget`.
    fn first_entry(widget: &gtk4::Widget) -> Option<gtk4::Editable> {
        if let Some(e) = widget.downcast_ref::<gtk4::Editable>() {
            return Some(e.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(e) = first_entry(&c) {
                return Some(e);
            }
            child = c.next_sibling();
        }
        None
    }

    /// A half-filled form keeps its widgets, and so its unsent answer, when the view returns to
    /// the end past more than a window of rows that waited, and on a jump far from the window:
    /// neither starts the window over while it is built.
    pub(crate) fn a_pending_answer_survives_returning_to_the_end_and_a_far_jump() {
        use agent_core::form::{FieldInput, Form, FormField};
        let ctx = glib::MainContext::default();
        let pump = || while ctx.iteration(false) {};
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        for i in 0..300 {
            live_step(&view, &format!("early-{i}"), None);
        }
        let form = Form::Fields {
            fields: vec![FormField {
                name: "repo".into(),
                title: None,
                description: None,
                required: true,
                input: FieldInput::Text {
                    format: None,
                    min_length: None,
                    max_length: None,
                    default: None,
                },
            }],
        };
        view.apply(
            &Envelope::new(Event::FormRequested {
                server: "github".into(),
                message: "Which repo?".into(),
                form,
            })
            .request("f"),
        );
        for i in 0..600 {
            live_step(&view, &format!("mid-{i}"), None);
        }
        pump();
        let card = t
            .with_row("form:f", |r| r.widget())
            .expect("the form is built");
        let field = first_entry(&card).expect("a text field");
        field.set_text("half-typed");
        // Away (to the form), then more than a window of rows arrives and waits.
        t.scroll_to_card("form:f");
        for i in 0..200 {
            live_step(&view, &format!("late-{i}"), None);
        }
        pump();
        assert!(
            t.tail_len() > transcript::WINDOW,
            "{} waiting",
            t.tail_len()
        );
        view.scroll_to_end();
        pump();
        let built = |id: &str| t.with_row(id, |_| ()).is_some();
        assert!(built("late-199"), "back at the end");
        assert_eq!(t.with_row("form:f", |r| r.widget()).as_ref(), Some(&card));
        assert_eq!(field.text(), "half-typed", "the answer survives");
        // A jump far above the window builds its way there instead of starting over.
        assert!(!built("early-0"));
        t.scroll_to_card("early-0");
        assert!(built("early-0"));
        assert_eq!(t.with_row("form:f", |r| r.widget()).as_ref(), Some(&card));
        assert_eq!(field.text(), "half-typed");
        window.destroy();
    }

    /// History reduced on another thread and shown is what the replay on the main thread made:
    /// each reply under its own agent, and what it left open settled.
    #[test]
    fn history_reduced_off_the_main_thread_replays_the_same() {
        use agent_core::event::{ItemKind, ItemStatus, StreamKind, TurnState};
        crate::testutil::adw_init().expect("libadwaita");
        let say = |id: &str, text: &str| {
            [
                Envelope::item_started(id, ItemKind::AssistantMessage, "", None, None),
                Envelope::delta(id, StreamKind::Assistant, text),
                Envelope::item_completed(id, ItemStatus::Completed, None, None),
            ]
        };
        let claude = Some(Driver::Claude);
        let mut history: Vec<(Option<Driver>, Envelope)> = Vec::new();
        history.push((claude, Envelope::new(Event::TurnStarted { model: None })));
        history.extend(say("a", "from the first").map(|e| (claude, e)));
        history.push((claude, Envelope::turn_completed(TurnState::Completed, None)));
        history.push((None, Envelope::new(Event::TurnStarted { model: None })));
        history.extend(say("b", "from the current").map(|e| (None, e)));
        // Left open: a command that never finished, in a turn that never ended.
        let open = Envelope::item_started("c", ItemKind::Command, "sleep 1", None, None);
        history.push((None, open));

        // As a view is at its first build: no agent behind it.
        let unstarted = || {
            let backend = StubBackend::new(Driver::Codex);
            backend.status.borrow_mut().alive = false;
            ChatView::new(backend)
        };
        let synchronous = unstarted();
        synchronous.replay_by_agent(&history);
        let envs = history.clone();
        let replayed = std::thread::spawn(move || Replayed::reduce(&envs, Driver::Codex, false))
            .join()
            .expect("reduced");
        let shown = unstarted();
        shown.show_replayed(replayed);
        let of = |inner: Rc<Inner>| {
            let model = inner.model.borrow();
            let mut items: Vec<_> = model
                .all_item_ids()
                .iter()
                .map(|id| format!("{:?}", model.get(id)))
                .collect();
            items.sort();
            let revision = inner.activity.borrow().revision;
            let rows = inner.transcript.row_count();
            (model.order().to_vec(), items, model.running, revision, rows)
        };
        let expected = of(synchronous.inner().expect("view"));
        assert!(expected.4 > 0 && !expected.2, "{expected:?}");
        assert_eq!(of(shown.inner().expect("view")), expected);
    }

    /// Loading older pages all the way to the first row keeps the rows built within the budget,
    /// the far end waiting as a tail, and scrolling down again brings it back, still within it.
    #[test]
    fn loading_older_rows_stays_within_the_budget() {
        use transcript::ROW_BUDGET;
        crate::testutil::adw_init().expect("libadwaita");
        let ctx = glib::MainContext::default();
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        for i in 0..1500 {
            live_step(&view, &format!("s{i}"), None);
        }
        let built = |id: &str| t.with_row(id, |_| ()).is_some();
        let (_, adj) = t.scroll_parts();
        let at_end = || adj.value() + adj.page_size() >= adj.upper() - 1.0;
        let pause = |ms: u64| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            let _ = crate::testutil::pump_until(&ctx, 5, || std::time::Instant::now() > until);
        };
        assert!(crate::testutil::pump_until(&ctx, 20, || {
            adj.upper() > adj.page_size() + 1000.0 && at_end()
        }));
        // The user scrolls up to the top of what is built, again and again.
        while !built("s0") {
            adj.set_value(0.0);
            pause(50);
            let top = t.materialised();
            t.load_older(&inner.model.borrow());
            assert!(crate::testutil::pump_until(&ctx, 20, || {
                t.row_count() <= ROW_BUDGET && adj.value() > 0.0
            }));
            assert!(top > 0);
        }
        assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
        assert!(t.tail_len() > 0 && t.jump_shown(), "the far end waits");
        assert!(!built("s1499"));
        // And down again: each page comes back, and the oldest go.
        assert!(
            crate::testutil::pump_until(&ctx, 60, || {
                if t.tail_len() > 0 || !at_end() {
                    adj.set_value(adj.upper() - adj.page_size() - 200.0);
                    pause(20);
                    adj.set_value(adj.upper() - adj.page_size());
                }
                assert!(t.row_count() <= ROW_BUDGET + transcript::PAGE);
                built("s1499") && t.tail_len() == 0
            }),
            "{} waiting: {}",
            t.tail_len(),
            t.scroll_debug()
        );
        pause(200);
        assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
        assert!(!built("s0"), "the oldest went");
        window.destroy();
    }

    /// Steps arriving in an expanded sub-agent while the user reads inside it, away from the
    /// end, wait once the window is at its budget: the rows stay within it and the view does
    /// not move; returning to the end builds the newest of them.
    pub(crate) fn nested_steps_arriving_while_reading_a_card_stay_within_the_budget() {
        use agent_core::event::ItemKind;
        use transcript::ROW_BUDGET;
        let ctx = glib::MainContext::default();
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        for i in 0..620 {
            live_step(&view, &format!("s{i}"), None);
        }
        view.apply(&Envelope::item_started(
            "agent",
            ItemKind::Subagent,
            "Agent",
            None,
            None,
        ));
        for c in 0..50 {
            live_step(&view, &format!("agent-c{c}"), Some("agent"));
        }
        // Rows after the card, so a jump into it leaves the view well away from the end.
        for i in 0..20 {
            live_step(&view, &format!("after-{i}"), None);
        }
        assert!(t.row_count() <= ROW_BUDGET);
        let top = || {
            t.row_bounds_in_viewport("agent-c45")
                .filter(|(b, _)| b.height() > 0.0)
                .map(|(b, _)| b.y())
        };
        // Laid out (the scroller knows its content) and following the end, as a live view is
        // before the user jumps.
        let (_, adj) = t.scroll_parts();
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            top().is_some()
                && adj.upper() > adj.page_size() + 1000.0
                && adj.value() + adj.page_size() >= adj.upper() - 1.0
        }));
        t.scroll_to_card("agent-c45");
        let settle = || {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(1500);
            let _ = crate::testutil::pump_until(&ctx, 3, || std::time::Instant::now() > until);
        };
        settle();
        assert!(
            top().is_some_and(|y| (-400.0..=400.0).contains(&y)),
            "the jump did not reach the step: {:?} {}",
            top(),
            t.scroll_debug()
        );
        assert!(!t.last_row_overflow().expect("rows").1, "away from the end");
        let before = top().expect("laid out");
        for c in 50..1050 {
            live_step(&view, &format!("agent-c{c}"), Some("agent"));
            assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
        }
        // Frames go by: whatever would move the view has had its layout.
        settle();
        let after = top().expect("still built");
        assert!(
            (after - before).abs() < 1.0,
            "the view moved: {before} -> {after}"
        );
        assert!(t.with_row("agent-c1049", |_| ()).is_none(), "it waits");
        view.scroll_to_end();
        while ctx.iteration(false) {}
        assert!(
            t.with_row("agent-c1049", |_| ()).is_some(),
            "built back at the end"
        );
        assert!(t.row_count() <= ROW_BUDGET, "{} rows", t.row_count());
        window.destroy();
    }

    /// A jump to a step inside a collapsed card opens the card (in the model, so it stays open)
    /// and lands on the step.
    pub(crate) fn a_jump_into_a_collapsed_card_lands_on_its_step() {
        use agent_core::event::ItemKind;
        let ctx = glib::MainContext::default();
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        view.apply(&Envelope::item_started(
            "box",
            ItemKind::Subagent,
            "Agent",
            None,
            None,
        ));
        for c in 0..5 {
            live_step(&view, &format!("box-c{c}"), Some("box"));
        }
        inner.row_event(RowEvent::Toggle {
            id: "box".into(),
            expanded: false,
        });
        for i in 0..40 {
            live_step(&view, &format!("after-{i}"), None);
        }
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            t.row_bounds_in_viewport("after-39")
                .is_some_and(|(b, _)| b.height() > 0.0)
        }));
        t.scroll_to_card("box-c2");
        assert!(inner.model.borrow().get("box").is_some_and(|i| i.expanded));
        let landed = || {
            t.row_bounds_in_viewport("box-c2")
                .is_some_and(|(b, _)| b.height() > 0.0 && (0.0..=160.0).contains(&b.y()))
        };
        assert!(
            crate::testutil::pump_until(&ctx, 10, landed),
            "the jump never showed the step: {}",
            t.scroll_debug()
        );
        window.destroy();
    }

    /// A jump to a built row, and the shelf's jump-and-focus to a built question, each move the
    /// view once, onto the row, from bounds read after a layout.
    pub(crate) fn a_jump_to_a_built_row_moves_once_onto_it() {
        use agent_core::event::{Question, QuestionOption, QuestionSource};
        let ctx = glib::MainContext::default();
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        for i in 0..40 {
            live_step(&view, &format!("s{i}"), None);
        }
        view.apply(
            &Envelope::new(Event::QuestionRequested {
                questions: vec![Question {
                    id: "q".into(),
                    header: "Pick".into(),
                    question: "Which one?".into(),
                    options: ["one", "two"]
                        .iter()
                        .map(|o| QuestionOption {
                            label: (*o).into(),
                            description: None,
                            preview: None,
                        })
                        .collect(),
                    multi_select: false,
                }],
                source: QuestionSource::Agent,
            })
            .request("q1"),
        );
        for i in 40..80 {
            live_step(&view, &format!("s{i}"), None);
        }
        let (_, adj) = t.scroll_parts();
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            adj.upper() > adj.page_size() + 1000.0
                && adj.value() + adj.page_size() >= adj.upper() - 1.0
        }));
        let settle = || {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(1000);
            let _ = crate::testutil::pump_until(&ctx, 3, || std::time::Instant::now() > until);
        };
        settle();
        let near_top = |id: &str| {
            t.row_bounds_in_viewport(id)
                .is_some_and(|(b, _)| (30.0..=50.0).contains(&b.y()))
        };
        let moves = || t.settle_counts().1;
        let before = moves();
        t.scroll_to_card("s20");
        settle();
        assert!(near_top("s20"), "landed on the row: {}", t.scroll_debug());
        assert_eq!(moves() - before, 1, "one move for one jump");

        let question = inner
            .model
            .borrow()
            .item_for_request("q1")
            .cloned()
            .expect("the question");
        let before = moves();
        assert!(t.focus_pending_card(&question));
        settle();
        assert!(
            near_top(&question),
            "landed on the card: {}",
            t.scroll_debug()
        );
        assert_eq!(moves() - before, 1, "one move for the jump and its focus");
        let focus = gtk4::prelude::RootExt::focus(&window).expect("focused");
        let card = t.with_row(&question, |r| r.widget()).expect("built");
        assert!(focus.is_ancestor(&card), "the first answer has focus");
        window.destroy();
    }

    /// Back at the end, a focused "later steps" button is not compacted away: the steps it stood
    /// for are built in place and focus moves to the first of them.
    pub(crate) fn a_focused_later_steps_button_hands_focus_on_back_at_the_end() {
        use agent_core::event::ItemKind;
        let ctx = glib::MainContext::default();
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        for i in 0..620 {
            live_step(&view, &format!("s{i}"), None);
        }
        view.apply(&Envelope::item_started(
            "agent",
            ItemKind::Subagent,
            "Agent",
            None,
            None,
        ));
        for c in 0..50 {
            live_step(&view, &format!("agent-c{c}"), Some("agent"));
        }
        for i in 0..20 {
            live_step(&view, &format!("after-{i}"), None);
        }
        let (_, adj) = t.scroll_parts();
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            adj.upper() > adj.page_size() + 1000.0
                && adj.value() + adj.page_size() >= adj.upper() - 1.0
        }));
        t.scroll_to_card("agent-c45");
        let until = std::time::Instant::now() + std::time::Duration::from_millis(1000);
        let _ = crate::testutil::pump_until(&ctx, 3, || std::time::Instant::now() > until);
        assert!(
            t.row_bounds_in_viewport("agent-c45")
                .is_some_and(|(b, _)| (0.0..=160.0).contains(&b.y())),
            "the jump did not land: {:?} {}",
            t.row_bounds_in_viewport("agent-c45").map(|(b, _)| b.y()),
            t.scroll_debug()
        );
        // Built until the window reaches its budget, then they wait.
        for c in 50..700 {
            live_step(&view, &format!("agent-c{c}"), Some("agent"));
        }
        let (waiting, button) = t
            .later_of("agent")
            .unwrap_or_else(|| panic!("steps wait: {} rows", t.row_count()));
        assert!(waiting >= transcript::CHILD_CAP, "{waiting} waiting");
        let first = format!("agent-c{}", 700 - waiting);
        assert!(button.grab_focus());
        view.scroll_to_end();
        while ctx.iteration(false) {}
        assert!(t.later_of("agent").is_none(), "the steps are built");
        let focus = gtk4::prelude::RootExt::focus(&window).expect("focus stays in the window");
        let row = t.with_row(&first, |r| r.widget()).expect("built in place");
        assert!(
            focus == row || focus.is_ancestor(&row),
            "focus moved to the first step the button stood for"
        );
        window.destroy();
    }

    /// A pending jump always ends: it lands once from a fractional scroll position (the viewport
    /// lays its content out at a whole-pixel offset), it is dropped when its row goes while it
    /// waits, and it gives up after a bounded number of frames if its layout never comes.
    pub(crate) fn a_pending_jump_lands_or_ends() {
        use agent_core::event::ItemKind;
        let ctx = glib::MainContext::default();
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        for i in 0..80 {
            live_step(&view, &format!("s{i}"), None);
        }
        let (_, adj) = t.scroll_parts();
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            adj.upper() > adj.page_size() + 1000.0
                && adj.value() + adj.page_size() >= adj.upper() - 1.0
        }));
        let settle = || {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(1000);
            let _ = crate::testutil::pump_until(&ctx, 3, || std::time::Instant::now() > until);
        };
        // The user scrolls to a fractional position, then jumps.
        adj.set_value((adj.upper() - adj.page_size() - 600.0).floor() + 0.75);
        settle();
        assert!((adj.value().fract() - 0.75).abs() < 1e-6, "{}", adj.value());
        let before = t.settle_counts().1;
        t.scroll_to_card("s20");
        settle();
        assert!(!t.jump_pending(), "the jump ended: {}", t.scroll_debug());
        assert!(
            t.row_bounds_in_viewport("s20")
                .is_some_and(|(b, _)| (30.0..=50.0).contains(&b.y())),
            "landed on the row: {}",
            t.scroll_debug()
        );
        assert_eq!(t.settle_counts().1 - before, 1, "once");

        // Its row goes while it waits: the jump goes with it, whatever the layout.
        view.apply(&Envelope::item_started(
            "q1",
            ItemKind::UserMessage,
            "queued",
            None,
            None,
        ));
        t.set_never_laid_out(true);
        t.scroll_to_card("q1");
        assert!(t.jump_pending());
        let changes = inner.model.borrow_mut().remove_item("q1");
        inner.handle(changes);
        t.settle_now();
        assert!(!t.jump_pending(), "a gone row ends its jump");

        // A layout that never comes: the jump gives up after a bounded wait, measured in
        // frame-clock time (aged here, so no display rate decides it).
        t.scroll_to_card("s30");
        assert!(t.jump_pending());
        t.settle_now();
        assert!(t.jump_pending(), "the wait has only started");
        t.age_clock(1_000_000);
        t.settle_now();
        assert!(t.jump_pending(), "not before its patience is spent");
        t.age_clock(2_000_000);
        t.settle_now();
        assert!(!t.jump_pending(), "the jump gave up: {}", t.scroll_debug());
        t.set_never_laid_out(false);
        window.destroy();
    }

    /// A jump asked for before the transcript was ever laid out (a thread just replayed, its
    /// page not on screen yet) waits for its row and lands on it, never at the end; and one
    /// whose transcript is hidden meanwhile is kept until it shows again.
    pub(crate) fn a_jump_before_any_layout_waits_for_its_row() {
        use agent_core::event::{ItemKind, ItemStatus};
        let ctx = glib::MainContext::default();
        let view = ChatView::new(StubBackend::new(Driver::Claude));
        let mut history = Vec::new();
        for i in 0..80 {
            let id = format!("s{i}");
            history.push(Envelope::item_started(
                &id,
                ItemKind::Command,
                format!("echo {id}"),
                None,
                None,
            ));
            history.push(Envelope::item_completed(
                &id,
                ItemStatus::Completed,
                Some("ok"),
                None,
            ));
        }
        view.replay(&history);
        let inner = view.inner().expect("view");
        let t = &inner.transcript;
        // Among the rows the first paint built, well above the end; nothing laid out yet.
        t.scroll_to_card("s55");
        assert!(t.jump_pending(), "the jump waits: {}", t.scroll_debug());
        assert_eq!(t.pending_jump_id().as_deref(), Some("s55"));

        let window = gtk4::Window::new();
        window.set_default_size(700, 600);
        window.set_child(Some(&view));
        window.present();
        assert!(
            crate::testutil::pump_until(&ctx, 10, || !t.jump_pending()),
            "the jump ended: {}",
            t.scroll_debug()
        );
        assert!(
            t.row_in_view("s55") && !t.at_end(),
            "it landed on its row, not the end: {}",
            t.scroll_debug()
        );

        // Hidden while it waits (its page left the screen): kept, and placed once shown.
        t.scroll_to_card("s20");
        t.widget().set_visible(false);
        t.settle_now();
        assert!(t.jump_pending(), "a hidden row keeps its jump");
        assert_eq!(t.pending_jump_id().as_deref(), Some("s20"));
        t.widget().set_visible(true);
        assert!(
            crate::testutil::pump_until(&ctx, 10, || !t.jump_pending()),
            "the jump ended once shown: {}",
            t.scroll_debug()
        );
        assert!(
            t.row_in_view("s20") && !t.at_end(),
            "it landed on its row once shown: {}",
            t.scroll_debug()
        );
        window.destroy();
    }

    /// A jump into a card still opening is never given up while it opens, however long the
    /// revealer's transition runs against the display's frame rate.
    pub(crate) fn a_jump_into_an_opening_card_waits_for_it() {
        use agent_core::event::ItemKind;
        let ctx = glib::MainContext::default();
        let (view, window, inner) = live_window();
        let t = &inner.transcript;
        let settings = gtk4::Settings::default().expect("settings");
        let animations = settings.is_gtk_enable_animations();
        settings.set_gtk_enable_animations(true);
        view.apply(&Envelope::item_started(
            "agent",
            ItemKind::Subagent,
            "Agent",
            None,
            None,
        ));
        for i in 0..5 {
            live_step(&view, &format!("c{i}"), Some("agent"));
        }
        inner.row_event(RowEvent::Toggle {
            id: "agent".into(),
            expanded: false,
        });
        for i in 0..40 {
            live_step(&view, &format!("s{i}"), None);
        }
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            t.row_bounds_in_viewport("s39")
                .is_some_and(|(b, _)| b.height() > 0.0)
        }));
        t.scroll_to_card("c2");
        assert!(t.jump_pending(), "{}", t.scroll_debug());
        // However much time passes while the card opens, the jump is kept.
        assert!(
            t.jump_opening(),
            "the card is opening: {}",
            t.scroll_debug()
        );
        t.settle_now();
        t.age_clock(10_000_000);
        t.settle_now();
        assert!(t.jump_pending(), "kept while its card opens");
        let landed = || {
            !t.jump_pending()
                && t.row_bounds_in_viewport("c2")
                    .is_some_and(|(b, _)| b.height() > 0.0 && (0.0..=160.0).contains(&b.y()))
        };
        assert!(
            crate::testutil::pump_until(&ctx, 10, landed),
            "the jump never landed on its step: {}",
            t.scroll_debug()
        );
        settings.set_gtk_enable_animations(animations);
        window.destroy();
    }

    pub(crate) fn ui_checks() {
        replay_fills_the_window_in_steps();
        a_pending_jump_lands_or_ends();
        a_jump_before_any_layout_waits_for_its_row();
        a_jump_into_an_opening_card_waits_for_it();
        a_jump_to_a_built_row_moves_once_onto_it();
        a_focused_later_steps_button_hands_focus_on_back_at_the_end();
        live_append_keeps_the_window_bounded();
        a_pending_answer_survives_returning_to_the_end_and_a_far_jump();
        nested_steps_arriving_while_reading_a_card_stay_within_the_budget();
        a_jump_into_a_collapsed_card_lands_on_its_step();
        cards::tests::a_closed_revealer_measures_its_child_unless_hidden();
        all_subagent_cards_toggle_together();
        model_chip_follows_pending_acceptance_and_rejection();
        stale_replay_checks();
        interruption::tests::answering_from_the_shelf_reenters_safely();
        interruption::tests::the_shelf_holds_requests_it_must_not_grant_unseen();
        requests_ui_checks();
        thinking_strip_follows_the_turn();
        context_offer_warns_once_and_acts_only_on_click();
        follow::tests::a_followed_scroller_tracks_its_end_until_the_user_scrolls_up();
        composer::tests::stop_preserves_a_draft_and_completions_stay_in_the_field();
        panels::tests::changing_effort_does_not_switch_until_row_activation();
        panels::tests::each_server_is_a_group_and_a_pick_moves_the_thread_to_it();
        panels::tests::a_reconnect_in_flight_shows_on_its_row();
        escape_closes_the_model_picker();
        usage::tests::compact_scope_does_not_filter_provider_comparison();
        cards::tests::file_changes_and_permission_details_have_distinct_actions();
        form_card::tests::form_and_link_cards();
        cards::tests::click_targets_hold_no_selectable_labels();
        cards::tests::blocks_copy_and_long_output_shows_full();
        git_card::tests::the_section_shows_the_reading_and_hides_for_anything_else();
        cards::tests::a_git_approval_reads_as_its_operation();
        whole_view_has_no_dead_click_targets();
        approval_row_precedes_its_step();
        live_rows_make_an_entrance_and_replayed_rows_do_not();
        activity_panel::tests::panel_follows_running_subagents();
        subagents::tests::worker_group_updates_without_rebuilding_its_row();
        subagents::tests::a_long_sub_agent_opens_on_its_newest_steps();
        subagents::tests::names_are_never_squeezed_into_a_column();
        delegation::tests::ui_checks();
        image_gallery::tests::gallery_ui_checks();
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend.clone());
        // A focus-chasing viewport scrolled back up to a spent card and let go of the bottom.
        assert!(
            !view
                .inner()
                .is_some_and(|i| i.transcript.scrolls_to_focus()),
            "the transcript must not scroll to keyboard focus"
        );
        let hint = || {
            view.inner()
                .map(|i| i.composer.placeholder_text())
                .unwrap_or_default()
        };
        assert!(hint().starts_with("Message Claude"), "{}", hint());

        // The backend switches agent; the view hears of it only as events, never as a status
        // refresh, and the composer's hint must still follow.
        backend.switch(Driver::Agy, None, None);
        view.sink()(&Envelope::new(agent_core::event::Event::ModelChanged {
            model: "gemini-3.1-pro-high".into(),
        }));
        assert!(!hint().contains("Claude"), "{}", hint());
        assert!(hint().starts_with("Message Antigravity"), "{}", hint());

        backend.switch(Driver::Codex, None, None);
        view.sink()(&Envelope::new(agent_core::event::Event::ModelChanged {
            model: "gpt-5-codex".into(),
        }));
        assert!(hint().starts_with("Message Codex"), "{}", hint());

        // A mode picked in the header offers to become the agent's default; a mode the agent
        // reports moves the picker without offering anything.
        let chosen: Rc<RefCell<Vec<(Driver, Mode)>>> = Rc::default();
        let seen = chosen.clone();
        view.connect_action(move |a| {
            if let ViewAction::ModeChosen { driver, mode } = a {
                seen.borrow_mut().push((*driver, *mode));
            }
        });
        let picker = view.inner().map(|i| i.header.mode.clone()).expect("view");
        let index = |m: Mode| header::MODES.iter().position(|x| *x == m).unwrap_or(0) as u32;
        picker.set_selected(index(Mode::AcceptEdits));
        assert_eq!(*chosen.borrow(), [(Driver::Codex, Mode::AcceptEdits)]);
        view.sink()(&Envelope::new(agent_core::event::Event::ModeChanged {
            mode: Mode::Ask,
        }));
        assert_eq!(
            picker.selected(),
            index(Mode::Ask),
            "the picker follows the agent"
        );
        assert_eq!(chosen.borrow().len(), 1, "a reported mode offers nothing");
        view.sink()(&Envelope::new(Event::ModeChangeDeferred {
            requested: Mode::AcceptEdits,
            effective: Mode::Ask,
        }));
        assert_eq!(picker.selected(), index(Mode::Ask));
        assert_eq!(
            picker.tooltip_text().as_deref(),
            Some("Next turn: Accept edits")
        );
        view.sink()(&Envelope::new(Event::ModeChanged {
            mode: Mode::AcceptEdits,
        }));
        assert_eq!(picker.selected(), index(Mode::AcceptEdits));
        assert_eq!(
            picker.tooltip_text().as_deref(),
            Some("Accept edits (/mode)")
        );
        assert_eq!(
            chosen.borrow().len(),
            1,
            "deferred adoption is not another user choice"
        );

        // The header says whether the thread is still working, counting its background work;
        // the stop button follows the main turn only.
        {
            use agent_core::event::{BackgroundTask, BackgroundTaskKind, Event, TurnState};
            let inner = view.inner().expect("view");
            let shown = || (inner.header.activity_shown(), inner.composer.shows_stop());
            let background = |n: usize| {
                view.sink()(&Envelope::new(Event::BackgroundTasks {
                    tasks: (0..n)
                        .map(|i| BackgroundTask {
                            id: format!("t{i}"),
                            kind: BackgroundTaskKind::Agent,
                            description: Some(format!("Review part {i}")),
                            tool_use_id: None,
                        })
                        .collect(),
                }));
            };
            assert_eq!(shown(), (None, false), "a new thread says nothing");
            view.sink()(&Envelope::new(Event::TurnStarted { model: None }));
            assert_eq!(shown(), (Some("Working…".into()), true));
            background(2);
            assert_eq!(
                shown(),
                (Some("Working…, plus 2 in the background".into()), true)
            );
            view.sink()(&Envelope::turn_completed(TurnState::Completed, None));
            assert_eq!(
                shown(),
                (
                    Some(
                        "Main agent done, waiting on 2 background tasks: Review part 0, \
                         Review part 1"
                            .into()
                    ),
                    false
                ),
                "background work keeps the thread busy, but there is no turn to stop"
            );
            assert!(!inner.header.running_shown());
            background(0);
            assert_eq!(shown(), (Some("Completed".into()), false));
        }

        // The model-source listener goes away with the view.
        let source = Rc::new(CountingSource::default());
        view.set_model_source(source.clone());
        assert_eq!(source.listeners.len(), 1);
        view.set_model_source(source.clone());
        assert_eq!(source.listeners.len(), 1, "replacing a source leaves one");
        drop(view);
        assert_eq!(
            source.listeners.len(),
            0,
            "the dropped view left a listener"
        );
    }

    /// Answers every diff request at once with a canned reply, and records what was asked.
    struct FakeDiffs {
        asks: RefCell<Vec<DiffAsk>>,
        opened: RefCell<Vec<DiffAsk>>,
        in_editor: RefCell<Vec<DiffAsk>>,
        locations: RefCell<Vec<agent_kit::editor::Location>>,
        reply: crate::chat::DiffReply,
    }

    impl DiffSource for FakeDiffs {
        fn load(&self, ask: DiffAsk, done: Box<dyn FnOnce(crate::chat::DiffReply)>) {
            self.asks.borrow_mut().push(ask);
            done(self.reply.clone());
        }
        fn open_external(&self, ask: DiffAsk) {
            self.opened.borrow_mut().push(ask);
        }
        fn open_in_editor(&self, ask: DiffAsk, _parent: gtk4::Widget) {
            self.in_editor.borrow_mut().push(ask);
        }
        fn open_location(&self, location: agent_kit::editor::Location, _parent: gtk4::Widget) {
            self.locations.borrow_mut().push(location);
        }
    }

    /// While following the bottom, the newest row stays in view through a whole scripted turn
    /// (thinking, streamed markdown with code, a sub-agent, an approval, tool cards, the summary)
    /// and through sending prompts. Measured as the user sees it: the last row's bottom edge
    /// against the visible area, not the adjustment. A row may overflow for a frame while it
    /// grows; it must not stay below the fold. Run like the test below.
    #[test]
    #[ignore = "presents a window; run on a private display"]
    fn the_newest_row_stays_in_view_while_following() {
        let ctx = crate::testutil::native_init();
        let backend = demo::demo_backend();
        let view = ChatView::new(backend.clone());
        backend.connect(view.sink());
        let window = gtk4::Window::new();
        window.set_default_size(560, 460);
        window.set_child(Some(&view));
        window.present();
        let inner = view.inner().expect("view");
        // Samples every ~16 ms for `ms`; returns the most frames a stretch of the last row below
        // the fold (while following) lasted, and the worst overflow. Frames, not milliseconds:
        // a headless display draws about once a second. A row that grows is drawn below the fold
        // for the frame it grew in at most; the next frame must show it.
        let watch = |ms: u64, what: &str| -> (u64, f64) {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            let (mut since, mut longest, mut worst) = (None, 0u64, 0f64);
            while std::time::Instant::now() < until {
                while ctx.iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(16));
                let frame = inner.transcript.frames();
                match inner.transcript.last_row_overflow() {
                    Some((over, true)) if over > 2.0 => {
                        let start = *since.get_or_insert(frame);
                        let spanned = frame - start;
                        if spanned > longest {
                            longest = spanned;
                            eprintln!(
                                "  {what}: below the fold for {spanned} frames, over {over:.0}: {}",
                                inner.transcript.scroll_debug()
                            );
                        }
                        worst = worst.max(over);
                    }
                    _ => since = None,
                }
            }
            eprintln!("{what}: longest below-fold stretch {longest} frames, worst {worst:.0} px");
            crate::testutil::capture_window(
                &window,
                &format!("follow-bottom-{}", what.replace(' ', "-")),
            );
            (longest, worst)
        };
        backend.play_script();
        let script = watch(14_000, "scripted turn");
        let mut sends = Vec::new();
        for n in 0..3 {
            inner.submit(&format!("follow-up question {n}\nwith a second line"));
            sends.push(watch(3_500, &format!("send {n}")));
        }
        window.destroy();
        assert!(
            script.0 <= 1,
            "scripted turn left the newest row below the fold: {script:?}"
        );
        for (n, s) in sends.iter().enumerate() {
            assert!(
                s.0 <= 1,
                "send {n} left the newest row below the fold: {s:?}"
            );
        }
    }

    /// Needs a realised window and a running main loop, so it is not part of the window smoke
    /// test. Run it on a private display (an isolated Broadway or Xvfb session) with the test binary
    /// and `jump_to_latest_returns_to_the_bottom --ignored --nocapture`.
    #[test]
    #[ignore = "presents a window; run on a private display"]
    fn jump_to_latest_returns_to_the_bottom() {
        use agent_core::event::Event;
        crate::testutil::gtk_init().expect("GTK init");
        let ctx = glib::MainContext::default();
        let settle = |ms: u64| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < until {
                ctx.iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        let window = gtk4::Window::new();
        window.set_default_size(500, 400);
        window.set_child(Some(&view));
        window.present();
        let sink = view.sink();
        let note = |n: usize| {
            sink(&Envelope::new(Event::Notice {
                text: format!("message {n}\nwith a second line"),
            }));
        };
        for n in 0..400 {
            note(n);
        }
        settle(500);
        let (jump, adj) = view.inner().expect("view").transcript.scroll_parts();
        let at_end = |adj: &gtk4::Adjustment| adj.value() + adj.page_size() >= adj.upper() - 1.0;
        assert!(
            at_end(&adj),
            "follows the stream: {} {} {}",
            adj.value(),
            adj.page_size(),
            adj.upper()
        );

        // The user scrolls well up (then right to the top, which loads older rows), more
        // arrives, and the jump button shows; a click must bring the bottom back each time.
        let mut n = 400;
        for (round, up) in [600.0, f64::INFINITY, f64::INFINITY]
            .into_iter()
            .enumerate()
        {
            for _ in 0..3 {
                adj.set_value((adj.value() - up).max(0.0));
                settle(150);
            }
            note(n);
            n += 1;
            settle(300);
            eprintln!(
                "round {round} up: value {} page {} upper {} visible {}",
                adj.value(),
                adj.page_size(),
                adj.upper(),
                jump.is_visible()
            );
            assert!(!at_end(&adj), "stays where the user put it");
            assert!(jump.is_visible(), "the jump button shows");
            // A real click goes to whatever the pointer picks: it must be the button.
            let centre =
                gtk4::graphene::Point::new(jump.width() as f32 / 2.0, jump.height() as f32 / 2.0);
            let at = jump
                .compute_point(&window, &centre)
                .expect("button in the window");
            let picked = window.pick(
                f64::from(at.x()),
                f64::from(at.y()),
                gtk4::PickFlags::DEFAULT,
            );
            eprintln!(
                "picked at the button: {:?}",
                picked.as_ref().map(|w| w.type_().name())
            );
            assert!(
                picked.is_some_and(
                    |w| w == *jump.upcast_ref::<gtk4::Widget>() || w.is_ancestor(&jump)
                ),
                "a click on the button reaches it"
            );

            jump.emit_clicked();
            settle(500);
            eprintln!(
                "round {round} jump: value {} page {} upper {} visible {}",
                adj.value(),
                adj.page_size(),
                adj.upper(),
                jump.is_visible()
            );
            assert!(at_end(&adj), "jump returns to the bottom (round {round})");
            assert!(!jump.is_visible());
            note(n);
            n += 1;
            settle(300);
            assert!(at_end(&adj), "follows again after the jump");
        }
        window.destroy();
    }

    /// What the user sees of a view, for comparing a thread streamed while hidden with one
    /// streamed in view and one replayed from its stored events.
    #[derive(Debug, PartialEq)]
    struct Seen {
        /// Every materialised row, nested ones included: id, shown, allocated height.
        rows: Vec<(String, bool, i32)>,
        /// The header's sub-agent button: shown, count text, listed ids.
        subagents: (bool, String, Vec<String>),
        /// The header says the agent is working.
        running: bool,
        /// Approval cards: id, buttons shown, buttons sensitive, outcome line.
        approvals: Vec<(String, bool, bool, String)>,
        /// Tool cards still showing a spinner.
        spinning: Vec<String>,
        /// Reasoning cards: id, title, shown.
        reasoning: Vec<(String, String, bool)>,
        /// The jump-to-latest button shows.
        jump: bool,
        /// Dividers, notices and errors (their text), and replies (the agent credited).
        statics: Vec<(String, String)>,
    }

    fn seen(view: &ChatView) -> (Seen, Option<(f64, bool)>) {
        let inner = view.inner().expect("view");
        let model = inner.model.borrow();
        let mut ids = Vec::new();
        let mut stack: Vec<String> = model.order().iter().rev().cloned().collect();
        while let Some(id) = stack.pop() {
            if let Some(item) = model.get(&id) {
                stack.extend(item.children.iter().rev().cloned());
            }
            ids.push(id);
        }
        let t = &inner.transcript;
        let mut s = Seen {
            rows: Vec::new(),
            subagents: inner.subagent_button.state(),
            running: inner.header.running_shown(),
            approvals: Vec::new(),
            spinning: Vec::new(),
            reasoning: Vec::new(),
            jump: t.scroll_parts().0.is_visible(),
            statics: Vec::new(),
        };
        for id in ids {
            t.with_row(&id, |row| {
                let w = row.widget();
                s.rows.push((id.clone(), w.is_visible(), w.height()));
                match row {
                    cards::Row::Approval(a) => {
                        let (shown, sensitive, outcome) = a.actionable();
                        s.approvals.push((id.clone(), shown, sensitive, outcome));
                    }
                    cards::Row::Tool(c) if c.spinning() => s.spinning.push(id.clone()),
                    cards::Row::Reasoning(r) => {
                        let (title, shown) = r.reasoning_state();
                        s.reasoning.push((id.clone(), title, shown));
                    }
                    cards::Row::Assistant { root, .. } => {
                        // The agent the reply is credited to (its name in the row's head).
                        let mut name = String::new();
                        let mut stack: Vec<gtk4::Widget> = vec![root.clone().upcast()];
                        while let Some(w) = stack.pop() {
                            if w.has_css_class("agent-name") {
                                if let Some(l) = w.downcast_ref::<gtk4::Label>() {
                                    name = l.text().to_string();
                                }
                            }
                            let mut child = w.first_child();
                            while let Some(c) = child {
                                child = c.next_sibling();
                                stack.push(c);
                            }
                        }
                        s.statics.push((id.clone(), format!("reply by {name}")));
                    }
                    cards::Row::Static(w) | cards::Row::Switch { root: w, .. } => {
                        // Dividers and notices: the text they show.
                        let mut texts = Vec::new();
                        let mut stack = vec![w.clone()];
                        while let Some(w) = stack.pop() {
                            if let Some(l) = w.downcast_ref::<gtk4::Label>() {
                                texts.push(l.text().to_string());
                            }
                            let mut child = w.first_child();
                            while let Some(c) = child {
                                child = c.next_sibling();
                                stack.push(c);
                            }
                        }
                        s.statics.push((id.clone(), texts.join(" | ")));
                    }
                    _ => {}
                }
            });
        }
        (s, t.last_row_overflow())
    }

    /// A thread keeps receiving its stream while another tab is selected (its view unmapped: no
    /// layout, no frame ticks). Streams the demo turn, three sends and a sub-agent into two views
    /// at once: A in view the whole time, B on a tab page that is first shown (as a thread is
    /// built) and then left for another page. Each time B is shown again it must look exactly like
    /// A: every row's size, the newest row in view and followed, the sub-agent list, approval
    /// cards, thinking cards, spinners, the header. C replays B's recorded stream, as a thread
    /// opened later is built from the store, and must look the same too.
    ///
    /// A minimised window is not covered: neither this Wayland session nor XWayland lets a test
    /// restore a window it minimised itself (its frame clock never resumes), so the restored
    /// state cannot be observed.
    #[test]
    #[ignore = "presents a window; run on a private display"]
    fn a_thread_streamed_on_another_tab_shows_what_a_visible_one_does() {
        use agent_core::event::{Event, ItemKind, ItemStatus};
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let ctx = glib::MainContext::default();
        let pump = |ms: u64| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < until {
                while ctx.iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(8));
            }
        };
        // Each view sits in a tab view like the app's, all of one fixed width (wide enough that
        // no card's minimum width widens it), side by side in ONE window: separate windows
        // overlap, and the compositor stops laying out a covered one, which is not what is
        // measured here.
        let holder = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let scroller = gtk4::ScrolledWindow::new();
        scroller.set_child(Some(&holder));
        let main = gtk4::Window::new();
        main.set_default_size(1400, 700);
        main.set_child(Some(&scroller));
        let tabs_with = |view: &ChatView| {
            let tabs = adw::TabView::new();
            tabs.set_size_request(820, 640);
            let other = tabs.append(&gtk4::Label::new(Some("another thread")));
            let page = tabs.append(view);
            tabs.set_selected_page(&page);
            (tabs, other, page)
        };
        let a_backend = demo::demo_backend();
        let a = ChatView::new(a_backend.clone());
        a_backend.connect(a.sink());
        let b_backend = demo::demo_backend();
        let b = ChatView::new(b_backend.clone());
        // B's stream as the store records it: each envelope with the agent B was on when it
        // arrived (the store knows it from the provider thread the event is stored under).
        type Credited = Vec<(Option<Driver>, Envelope)>;
        let recorded: Rc<RefCell<Credited>> = Rc::default();
        let (b_sink, rec) = (b.sink(), recorded.clone());
        let b_weak = Rc::downgrade(&b_backend);
        let b_stream: EnvelopeSink = Rc::new(move |env: &Envelope| {
            let driver = b_weak.upgrade().map(|b| b.status().driver);
            rec.borrow_mut().push((driver, env.clone()));
            b_sink(env);
        });
        b_backend.connect(b_stream.clone());
        let (ta, _, _) = tabs_with(&a);
        holder.append(&ta);
        let (tb, b_other, b_page) = tabs_with(&b);
        holder.append(&tb);
        main.present();
        pump(800);
        let hide_b = || tb.set_selected_page(&b_other);
        let show_b = || tb.set_selected_page(&b_page);
        hide_b();
        pump(300);
        assert!(!b.is_mapped(), "B is off screen while streamed");

        a_backend.play_script();
        b_backend.play_script();
        pump(14_000);
        for n in 0..3 {
            let text = format!("follow-up question {n}\nwith a second line");
            a.inner().expect("a").submit(&text);
            b.inner().expect("b").submit(&text);
            pump(3_500);
        }
        // A sub-agent starts while B is hidden: B must list it once shown.
        let both = |env: Envelope| {
            a.sink()(&env);
            b_stream(&env);
        };
        both(Envelope::new(Event::TurnStarted { model: None }));
        both(Envelope::item_started(
            "bg1",
            ItemKind::Subagent,
            "Task",
            Some(serde_json::json!({"subagent_type": "Explore", "description": "Map the crate"})),
            None,
        ));
        both(Envelope::item_started(
            "bg1-read",
            ItemKind::FileRead,
            "Read",
            Some(serde_json::json!({"file_path": "src/main.rs"})),
            Some("bg1"),
        ));
        pump(1_000);
        show_b();
        pump(2_500);
        let (mid_a, mid_oa) = seen(&a);
        let (mid_b, mid_ob) = seen(&b);
        eprintln!(
            "mid-turn A: overflow {mid_oa:?} sub-agents {:?}",
            mid_a.subagents
        );
        eprintln!(
            "mid-turn B: overflow {mid_ob:?} sub-agents {:?}",
            mid_b.subagents
        );

        // It finishes, and the turn ends, while B is hidden again.
        hide_b();
        pump(300);
        both(Envelope::item_completed(
            "bg1-read",
            ItemStatus::Completed,
            Some("mapped"),
            None,
        ));
        both(Envelope::item_completed(
            "bg1",
            ItemStatus::Completed,
            Some("done"),
            None,
        ));
        both(Envelope::turn_completed(
            agent_core::event::TurnState::Completed,
            None,
        ));
        pump(1_000);
        show_b();

        // C: a thread opened later, built from B's stored events (as `build_thread` does:
        // replayed before it is in a window, then shown).
        let c_backend = demo::demo_backend();
        let c = ChatView::new(c_backend);
        c.replay_by_agent(&recorded.borrow());
        let (tc, _, _) = tabs_with(&c);
        holder.append(&tc);
        pump(2_500);
        let (sa, oa) = seen(&a);
        let (sb, ob) = seen(&b);
        let (sc, oc) = seen(&c);
        for (name, s, o) in [("A", &sa, oa), ("B", &sb, ob), ("C", &sc, oc)] {
            eprintln!(
                "{name}: overflow {o:?} jump {} running {} subagents {:?} spinning {:?}\n  approvals {:?}\n  reasoning {:?}\n  statics {:?}",
                s.jump, s.running, s.subagents, s.spinning, s.approvals, s.reasoning, s.statics
            );
        }
        let diff = |x: &Seen, y: &Seen| -> Vec<String> {
            let mut out = Vec::new();
            let (xs, ys) = (&x.rows, &y.rows);
            if xs.len() != ys.len() {
                out.push(format!("row count {} vs {}", xs.len(), ys.len()));
            }
            for (r, s) in xs.iter().zip(ys) {
                if r != s {
                    out.push(format!("{r:?} vs {s:?}"));
                }
            }
            out
        };
        eprintln!("rows A vs B: {:#?}", diff(&sa, &sb));
        eprintln!("rows A vs C: {:#?}", diff(&sa, &sc));
        main.destroy();

        let ok_overflow =
            |o: Option<(f64, bool)>| o.is_some_and(|(over, stick)| stick && over <= 2.0);
        assert!(
            ok_overflow(mid_ob),
            "B mid-turn: newest row in view {mid_ob:?}"
        );
        assert_eq!(mid_a, mid_b, "B mid-turn differs from A");
        assert!(
            mid_b.subagents.0,
            "a sub-agent started while hidden is listed"
        );
        assert!(ok_overflow(oa), "A: newest row in view {oa:?}");
        assert!(ok_overflow(ob), "B: newest row in view {ob:?}");
        assert!(ok_overflow(oc), "C (replay): newest row in view {oc:?}");
        assert_eq!(
            sa, sb,
            "the thread streamed while hidden differs from the one in view"
        );
        // Replayed with each event's own agent, every reply and "Continued in" divider is
        // credited as it was live (C's backend is on Claude, the agent the stream began on,
        // not the one it ended on).
        assert!(
            sc.statics
                .iter()
                .any(|(_, s)| s.starts_with("Continued in")),
            "the agent switch divider survives the replay: {:?}",
            sc.statics
        );
        assert_eq!(sa, sc, "the replayed thread differs from the one in view");
    }

    /// A thinking block whose text never streams (the model withheld it) must not end as an
    /// empty, openable "Thought process"; one with text stays openable.
    pub(crate) fn reasoning_ui_checks() {
        use agent_core::event::{ItemKind, ItemStatus, StreamKind};

        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        let sink = view.sink();
        let think = |id: &str, text: Option<&str>| {
            sink(&Envelope::item_started(
                id,
                ItemKind::Reasoning,
                "Thinking",
                None,
                None,
            ));
            if let Some(text) = text {
                sink(&Envelope::delta(id, StreamKind::Reasoning, text));
            }
            sink(&Envelope::item_completed(
                id,
                ItemStatus::Completed,
                None,
                None,
            ));
        };
        think("withheld", None);
        think("shared", Some("weighing two options"));
        // Row updates are flushed on idle, as a frame would.
        let ctx = glib::MainContext::default();
        while ctx.iteration(false) {}
        let state = |id: &str| {
            view.inner().and_then(|i| {
                i.transcript.with_row(id, |row| match row {
                    cards::Row::Reasoning(r) => Some(r.reasoning_state()),
                    _ => None,
                })
            })
        };
        let (_, shown) = state("withheld").flatten().expect("withheld row");
        assert!(
            !shown,
            "a withheld thought takes no space, so nothing jumps"
        );
        let (title, shown) = state("shared").flatten().expect("shared row");
        assert_eq!(title, "Thought process");
        assert!(shown);

        // Streaming must not re-lay out the whole block per frame: a collapsed card holds no
        // text, and an open one changes only its last paragraph's label.
        let delta = |text: &str| {
            sink(&Envelope::delta("long", StreamKind::Reasoning, text));
        };
        sink(&Envelope::item_started(
            "long",
            ItemKind::Reasoning,
            "Thinking",
            None,
            None,
        ));
        delta("first thought.\n\nsecond");
        while ctx.iteration(false) {}
        let labels = |id: &str| {
            view.inner()
                .and_then(|i| {
                    i.transcript.with_row(id, |row| match row {
                        cards::Row::Reasoning(r) => {
                            Some((r.reasoning_paragraphs(), r.reasoning_labels()))
                        }
                        _ => None,
                    })
                })
                .flatten()
                .expect("long row")
        };
        assert!(labels("long").0.is_empty(), "collapsed: no text laid out");
        if let Some(inner) = view.inner() {
            inner.row_event(RowEvent::Toggle {
                id: "long".into(),
                expanded: true,
            });
        }
        while ctx.iteration(false) {}
        let (texts, before) = labels("long");
        assert_eq!(texts, ["first thought.", "second"], "opening shows it all");
        delta(" thought, still going");
        while ctx.iteration(false) {}
        let (texts, after) = labels("long");
        assert_eq!(texts, ["first thought.", "second thought, still going"]);
        assert_eq!(
            before, after,
            "the paragraphs' labels are kept, not rebuilt"
        );

        // A Codex summary's markdown renders (bold, no `**`), and markup in the text stays
        // text.
        delta("\n\n**Planning** the listing\n\n<b>not bold</b>");
        while ctx.iteration(false) {}
        let (texts, labels_now) = labels("long");
        assert_eq!(texts[2], "Planning the listing", "no markers shown");
        assert_eq!(labels_now[2].label(), "<b>Planning</b> the listing");
        assert!(labels_now[2].uses_markup());
        assert_eq!(
            texts[3], "<b>not bold</b>",
            "source markup is shown as text"
        );
    }

    #[test]
    #[ignore = "presents a window; run on a private display"]
    fn long_tool_titles_keep_user_messages_inside_the_viewport() {
        let ctx = crate::testutil::native_init();
        let view = ChatView::new(StubBackend::new(Driver::Codex));
        let command = format!("git show {}", "a".repeat(820));
        let mut history = demo::DemoBackend::stress_history(180);
        history.push(Envelope::item_started(
            "wide-command",
            agent_core::event::ItemKind::Command,
            command.clone(),
            Some(serde_json::json!({"command": command})),
            None,
        ));
        history.push(Envelope::item_completed(
            "wide-command",
            agent_core::event::ItemStatus::Completed,
            Some("done"),
            None,
        ));
        let path = format!("src/{}.rs", "x".repeat(820));
        history.push(Envelope::item_started(
            "wide-file",
            agent_core::event::ItemKind::FileChange,
            path.clone(),
            Some(serde_json::json!([{
                "path": path, "kind": {"type": "add"}, "diff": "+example"
            }])),
            None,
        ));
        history.push(Envelope::item_started(
            "visible-user",
            agent_core::event::ItemKind::UserMessage,
            "",
            None,
            None,
        ));
        history.push(Envelope::snapshot(
            "visible-user",
            agent_core::event::StreamKind::Assistant,
            "Can you still see this message?",
        ));
        view.replay(&history);
        let holder = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        holder.append(&view);
        let hidden = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        hidden.set_visible(false);
        let pane = gtk4::Paned::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .start_child(&holder)
            .end_child(&hidden)
            .shrink_start_child(true)
            .shrink_end_child(true)
            .build();
        let window = gtk4::Window::new();
        window.set_default_size(560, 460);
        window.set_child(Some(&pane));
        window.present();
        let inner = view.inner().expect("view");
        assert!(
            crate::testutil::pump_until(&ctx, 8, || inner.transcript.frames() >= 3),
            "layout frames"
        );
        let overflow = crate::testutil::overflowing_bins(view.upcast_ref());
        let (user, width) = inner
            .transcript
            .row_bounds_in_viewport("visible-user")
            .expect("user in viewport");
        let bottom = inner.transcript.last_row_overflow().expect("last row");
        let report = inner.transcript.scroll_debug();
        window.destroy();
        assert!(
            overflow.is_empty(),
            "content exceeds its viewport: {overflow:?}\n{report}"
        );
        assert!(
            user.x() >= 0.0 && user.x() + user.width() <= width as f32,
            "user row exceeds {width}px: {user:?}\n{report}"
        );
        assert!(
            bottom.0 <= 2.0 && bottom.1,
            "newest user message below viewport: {bottom:?}\n{report}"
        );
    }

    /// Measures what a streamed thinking block costs the main loop, per delta: the view's own
    /// work (reduce + row update), the size request the next frame then pays, and the real frame
    /// times. Prints numbers; asserts nothing. Run on a private display like the tests above,
    /// with `stream_cost_of_a_long_thinking_block --ignored --nocapture`.
    #[test]
    #[ignore = "presents a window; a measurement, run on a private display"]
    fn stream_cost_of_a_long_thinking_block() {
        use agent_core::event::{Event, ItemKind, StreamKind};
        use std::time::{Duration, Instant};
        crate::testutil::gtk_init().expect("GTK init");
        let ctx = glib::MainContext::default();
        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        let window = gtk4::Window::new();
        window.set_default_size(900, 700);
        window.set_child(Some(&view));
        window.present();
        let sink = view.sink();
        // A thread with history: the transcript box holds its full window of rows.
        for n in 0..140 {
            sink(&Envelope::new(Event::Notice {
                text: format!(
                    "earlier message {n}, long enough to wrap onto a second line of the transcript column"
                ),
            }));
        }
        let pump = |ms: u64| {
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until {
                while ctx.iteration(false) {}
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        pump(800);

        // Real frame times: before-paint to after-paint covers update, layout and paint.
        let clock = window.frame_clock().expect("frame clock");
        let frames: Rc<RefCell<Vec<f64>>> = Rc::default();
        let start: Rc<Cell<Option<Instant>>> = Rc::default();
        let s = start.clone();
        clock.connect_before_paint(move |_| s.set(Some(Instant::now())));
        let (s, f) = (start, frames.clone());
        clock.connect_after_paint(move |_| {
            if let Some(t) = s.take() {
                f.borrow_mut().push(t.elapsed().as_secs_f64() * 1e3);
            }
        });

        let pct = |v: &mut Vec<f64>| -> String {
            if v.is_empty() {
                return "n/a".into();
            }
            v.sort_by(f64::total_cmp);
            let at = |p: f64| v[((v.len() - 1) as f64 * p) as usize];
            format!(
                "n {} p50 {:.2} p90 {:.2} p99 {:.2} max {:.2} ms",
                v.len(),
                at(0.5),
                at(0.9),
                at(0.99),
                v[v.len() - 1]
            )
        };
        let words =
            "the model weighs whether the cache invalidation belongs in the reducer or the view ";
        for (round, expanded) in [(0, false), (1, true)] {
            let id = format!("think-{round}");
            sink(&Envelope::item_started(
                &id,
                ItemKind::Reasoning,
                "Thinking",
                None,
                None,
            ));
            pump(50);
            if expanded {
                if let Some(inner) = view.inner() {
                    inner.row_event(RowEvent::Toggle {
                        id: id.clone(),
                        expanded: true,
                    });
                }
                pump(400);
            }
            frames.borrow_mut().clear();
            let (mut apply, mut measure) = (Vec::new(), Vec::new());
            // The view's own width: the size the frame's layout asks for, so cached rows hit.
            let width = view.width();
            let began = Instant::now();
            for n in 0..1500 {
                // Paragraphs of about 500 characters, as thinking comes.
                let mut chunk = words[(n * 7) % 60..(n * 7) % 60 + 20].to_owned();
                if n % 25 == 24 {
                    chunk.push_str("\n\n");
                }
                let t = Instant::now();
                sink(&Envelope::delta(&id, StreamKind::Reasoning, chunk));
                while ctx.iteration(false) {}
                apply.push(t.elapsed().as_secs_f64() * 1e3);
                // The size request the next frame pays for what changed.
                let t = Instant::now();
                let _ = view.measure(gtk4::Orientation::Vertical, width);
                measure.push(t.elapsed().as_secs_f64() * 1e3);
                if n % 300 == 299 {
                    let recent = &measure[measure.len() - 50..];
                    eprintln!(
                        "    at {} chars: size request mean {:.2} ms",
                        (n + 1) * 20,
                        recent.iter().sum::<f64>() / 50.0
                    );
                }
                // About Claude's pace: deltas a few ms apart, so frames interleave.
                if n % 4 == 0 {
                    std::thread::sleep(Duration::from_millis(4));
                    while ctx.iteration(false) {}
                }
            }
            let wall = began.elapsed().as_secs_f64();
            eprintln!(
                "thinking {} ({} chars): wall {wall:.2} s",
                if expanded { "expanded" } else { "collapsed" },
                1500 * 20
            );
            eprintln!("  delta handling: {}", pct(&mut apply));
            eprintln!("  size request:   {}", pct(&mut measure));
            eprintln!("  frames:         {}", pct(&mut frames.borrow_mut()));
            sink(&Envelope::item_completed(
                &id,
                agent_core::event::ItemStatus::Completed,
                None,
                None,
            ));
            pump(200);
        }

        // The session's own per-delta work: one scrubbed store row per delta, on the main loop.
        let dir = std::env::temp_dir().join(format!("at-stream-cost-{}", std::process::id()));
        let store =
            agent_kit::store::Store::open(&dir.join("threads.db")).expect("temp store opens");
        let thread = store.create_thread("/tmp", None).expect("thread");
        let mut writes = Vec::new();
        for n in 0..1500 {
            let frame = serde_json::json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": &words[(n * 7) % 60..(n * 7) % 60 + 20]}}});
            let env = Envelope::new(Event::ContentDelta {
                stream: StreamKind::Reasoning,
                text: words[(n * 7) % 60..(n * 7) % 60 + 20].into(),
            })
            .item("msg:0")
            .raw(frame);
            let t = Instant::now();
            store.append_event(&thread, None, &env).expect("append");
            writes.push(t.elapsed().as_secs_f64() * 1e3);
        }
        eprintln!("  store append per delta: {}", pct(&mut writes));
        // Once per item: the completion re-scrubs the item's deltas (`heal_split_deltas`).
        let t = Instant::now();
        store
            .append_event(
                &thread,
                None,
                &Envelope::item_completed(
                    "msg:0",
                    agent_core::event::ItemStatus::Completed,
                    None,
                    None,
                ),
            )
            .expect("append");
        eprintln!(
            "  store append of the completion (heal over 1500 deltas): {:.2} ms",
            t.elapsed().as_secs_f64() * 1e3
        );
        // The status the view reads per envelope, with a realistic slash-command list.
        let mut status = status_of(Driver::Claude);
        status.commands = (0..150)
            .map(|n| agent_core::event::AgentCommand {
                name: format!("command-{n}"),
                description: Some("a slash command with a sentence of description".into()),
                argument_hint: None,
                kind: agent_core::event::AgentCommandKind::Command,
            })
            .collect();
        let t = Instant::now();
        for _ in 0..1500 {
            std::hint::black_box(status.clone());
        }
        eprintln!(
            "  status clone (150 commands): {:.4} ms each",
            t.elapsed().as_secs_f64() * 1e3 / 1500.0
        );
        let _ = std::fs::remove_dir_all(&dir);
        window.destroy();
    }

    /// The sub-agent explorer: the header lists the thread's sub-agents, and an open panel
    /// follows the one it shows as new steps arrive.
    pub(crate) fn subagent_ui_checks() {
        use agent_core::event::ItemKind;
        use serde_json::json;

        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        let inner = view.inner().expect("inner");
        let ctx = glib::MainContext::default();
        let pump = || while ctx.iteration(false) {};
        pump();
        assert!(
            !inner.subagent_button.state().0,
            "hidden with no sub-agents"
        );

        let sink = view.sink();
        let step = |id: &str, kind: ItemKind, parent: Option<&str>, input| {
            sink(&Envelope::item_started(id, kind, "Task", input, parent));
        };
        step(
            "agent1",
            ItemKind::Subagent,
            None,
            Some(
                json!({"subagent_type": "Explore", "description": "Map the crate", "prompt": "Map it"}),
            ),
        );
        step("read1", ItemKind::FileRead, Some("agent1"), None);
        pump();
        let (visible, count, ids) = inner.subagent_button.state();
        assert!(visible);
        assert_eq!(count, "1 active · 0 finished");
        assert_eq!(ids, ["agent1"]);

        inner.open_subagent("agent1");
        let panel = || inner.subagent_panel.borrow().clone().expect("panel open");
        assert_eq!(panel().steps_shown(), 1);
        let first = panel().row_widget("read1").expect("step row");
        step("read2", ItemKind::FileRead, Some("agent1"), None);
        // A step outside any sub-agent never touches the explorer.
        step("solo", ItemKind::Command, None, None);
        pump();
        assert_eq!(panel().steps_shown(), 2, "the panel follows new steps");
        assert_eq!(
            panel().row_widget("read1"),
            Some(first),
            "existing steps are updated in place, never rebuilt"
        );
        let (_, count, ids) = inner.subagent_button.state();
        assert_eq!((count.as_str(), ids.len()), ("1 active · 0 finished", 1));

        // A second one starts: running ones are listed first.
        step("agent2", ItemKind::Subagent, None, None);
        pump();
        // Done: it stays listed, after the running one and labelled done, and the panel the
        // user opened stays.
        sink(&Envelope::item_completed(
            "agent1",
            agent_core::event::ItemStatus::Completed,
            Some("mapped"),
            None,
        ));
        pump();
        let (visible, count, ids) = inner.subagent_button.state();
        assert!(visible, "a finished sub-agent keeps the button");
        assert_eq!(count, "1 active · 1 finished");
        assert_eq!(ids, ["agent2", "agent1"], "running first, finished after");
        assert_eq!(
            inner.subagent_button.statuses(),
            ["running", "completed · 2 steps"]
        );
        assert_eq!(panel().steps_shown(), 2, "the open panel keeps showing it");

        // A replayed thread whose sub-agent finished long ago still lists it.
        let replayed = ChatView::new(StubBackend::new(Driver::Claude));
        replayed.replay(&[
            Envelope::item_started(
                "old",
                ItemKind::Subagent,
                "Task",
                Some(json!({"subagent_type": "Explore", "description": "Old work"})),
                None,
            ),
            Envelope::item_completed(
                "old",
                agent_core::event::ItemStatus::Completed,
                Some("found it"),
                None,
            ),
        ]);
        pump();
        let r = replayed.inner().expect("replayed view");
        assert_eq!(
            r.subagent_button.state(),
            (
                true,
                "0 active · 1 finished".to_owned(),
                vec!["old".to_owned()]
            )
        );
        assert_eq!(r.subagent_button.statuses(), ["completed"]);
    }

    /// GTK checks of the diff viewer: the card's toggle, its buttons, the approval's diff.
    pub(crate) fn diff_ui_checks() {
        use agent_core::event::{Event, ItemKind, ResponseCapability};
        use agent_kit::filediff::{Origin, Shown};
        use serde_json::json;

        let backend = StubBackend::new(Driver::Claude);
        let view = ChatView::new(backend);
        let diff_text = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n";
        let source = Rc::new(FakeDiffs {
            asks: RefCell::default(),
            opened: RefCell::default(),
            in_editor: RefCell::default(),
            locations: RefCell::default(),
            reply: Ok(Shown {
                text: diff_text.to_owned(),
                origin: Origin::Checkpoint,
                omitted_lines: 0,
                clipped: false,
                files: vec!["src/a.rs".to_owned()],
                root: Some("/w".into()),
            }),
        });
        view.set_diff_source(source.clone());
        let sink = view.sink();
        let edit_input = json!({"file_path": "/w/src/a.rs", "old_string": "b", "new_string": "B"});
        sink(&Envelope::item_started(
            "edit1",
            ItemKind::FileChange,
            "Edit",
            Some(edit_input.clone()),
            None,
        ));
        sink(&Envelope::item_started(
            "cmd1",
            ItemKind::Command,
            "ls",
            Some(json!({"command": "ls"})),
            None,
        ));
        let inner = view.inner().expect("inner");
        let card = |id: &str| {
            inner.transcript.with_row(id, |row| match row {
                cards::Row::Tool(card) => Some(card.diff_buttons()),
                _ => None,
            })
        };

        // Only a file edit has a diff bar; the "Open in" button follows the configured tool.
        let tools = crate::diff_tool::DiffTools::shared();
        tools.set(None);
        assert_eq!(
            card("cmd1").flatten().map(|b| b.0),
            Some(false),
            "a command has no diff"
        );
        let (bar, open, _) = card("edit1").flatten().expect("edit card");
        assert!(bar && !open, "no tool configured: View diff only");
        tools.set(Some(agent_kit::difftool::PRESETS[0].tool()));
        assert_eq!(
            card("edit1").flatten(),
            Some((true, true, "Open in Meld".to_owned()))
        );
        tools.set(Some(agent_kit::difftool::DiffTool {
            name: "Kompare".into(),
            argv: vec!["kompare".into(), "{old}".into(), "{new}".into()],
        }));
        assert_eq!(
            card("edit1").flatten().map(|b| b.2),
            Some("Open in Kompare".to_owned())
        );

        // "Open in ‹editor›" follows Settings: the configured editor's name, else the plain
        // "Open" with the system handler and a tooltip saying it cannot jump to a line. It is
        // on offer either way, and asks the source with the item's id and input.
        let editors = crate::editor_tool::EditorTools::shared();
        editors.set(None);
        let editor_button = || {
            inner.transcript.with_row("edit1", |row| match row {
                cards::Row::Tool(card) => Some(card.editor_button()),
                _ => None,
            })
        };
        let (label, hint) = editor_button().flatten().expect("edit card");
        assert_eq!(label, crate::editor_tool::DEFAULT_LABEL);
        assert_eq!(hint.as_deref(), Some(crate::editor_tool::NO_EDITOR_HINT));
        editors.set(Some(agent_kit::editor::PRESETS[1].tool()));
        let (label, hint) = editor_button().flatten().expect("edit card");
        assert_eq!(label, "Open in Zed");
        assert!(hint.is_some_and(|h| h.contains("Zed")));
        inner.transcript.with_row("edit1", |row| {
            if let cards::Row::Tool(c) = row {
                c.click_open_editor();
            }
        });
        let asked = source.in_editor.borrow().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].item, "edit1");
        assert_eq!(asked[0].input, edit_input);
        assert!(source.opened.borrow().is_empty(), "not the diff tool");

        // A read's card offers "Open in ‹editor›" for the file and line it read, and asks the
        // source with them; a search (a pattern) and an edit card offer no such button.
        sink(&Envelope::item_started(
            "read1",
            ItemKind::FileRead,
            "Read",
            Some(json!({"file_path": "src/a.rs", "offset": 40, "limit": 5})),
            None,
        ));
        sink(&Envelope::item_started(
            "grep1",
            ItemKind::FileRead,
            "Grep",
            Some(json!({"pattern": "fn main", "path": "src"})),
            None,
        ));
        let read = |id: &str| {
            inner
                .transcript
                .with_row(id, |row| match row {
                    cards::Row::Tool(card) => Some(card.read_open()),
                    _ => None,
                })
                .flatten()
                .expect("tool card")
        };
        let (shown, label, tip) = read("read1");
        assert!(shown);
        assert_eq!(label, "Open in Zed");
        assert_eq!(tip.as_deref(), Some("Open src/a.rs:40 in Zed"));
        assert!(!read("grep1").0, "a search names no file");
        assert!(!read("edit1").0, "an edit has its own button");
        inner.transcript.with_row("read1", |row| {
            if let cards::Row::Tool(c) = row {
                c.click_read_open();
            }
        });
        let at = |path: &str, line: Option<u32>, column: Option<u32>| agent_kit::editor::Location {
            path: path.to_owned(),
            line,
            column,
        };
        assert_eq!(*source.locations.borrow(), [at("src/a.rs", Some(40), None)]);
        editors.set(None);
        let (_, label, tip) = read("read1");
        assert_eq!(label, crate::editor_tool::DEFAULT_LABEL);
        assert_eq!(tip.as_deref(), Some(crate::editor_tool::NO_EDITOR_HINT));

        // A reply's file links open in the editor: a link to a path, `path:line` in code, a
        // `file://` URL; a web link is left to GTK and code that is no file is no link.
        sink(&Envelope::item_started(
            "msg1",
            ItemKind::AssistantMessage,
            "",
            None,
            None,
        ));
        sink(
            &Envelope::new(Event::ContentDelta {
                stream: agent_core::event::StreamKind::Assistant,
                text: "See [the parser](src/b.rs#L9), `src/c.rs:3:2` and \
                       [docs](https://example.com/a.rs:4), not `x = 1`.\n\n\
                       Also [this](file:///w/d.rs)."
                    .into(),
            })
            .item("msg1"),
        );
        let activate = |href: &str| {
            inner
                .transcript
                .with_row("msg1", |row| match row {
                    cards::Row::Assistant { md, .. } => Some(md.activate_link(href)),
                    _ => None,
                })
                .flatten()
                .unwrap_or(false)
        };
        // Streamed text is drawn on the next frame's flush.
        let drawn = crate::testutil::pump_until(&glib::MainContext::default(), 5, || {
            inner
                .transcript
                .with_row("msg1", |row| match row {
                    cards::Row::Assistant { md, .. } => md.link_label("file:///w/d.rs"),
                    _ => None,
                })
                .flatten()
                .is_some()
        });
        assert!(drawn, "the reply was drawn");
        source.locations.borrow_mut().clear();
        assert!(activate("src/b.rs#L9"), "a path link is handled");
        assert!(activate("src/c.rs:3:2"), "a location in code is a link");
        assert!(activate("file:///w/d.rs"));
        // Not activated here: GTK would hand it to the system's browser.
        assert!(
            agent_kit::editor::file_link("https://example.com/a.rs:4").is_none(),
            "a web link is GTK's"
        );
        assert!(!activate("x = 1"), "code that names no file is no link");
        assert_eq!(
            *source.locations.borrow(),
            [
                at("src/b.rs", Some(9), None),
                at("src/c.rs", Some(3), Some(2)),
                at("/w/d.rs", None, None),
            ]
        );

        // Toggling View diff asks the source with the item's id and input, and shows the answer.
        inner.transcript.with_row("edit1", |row| {
            if let cards::Row::Tool(c) = row {
                c.click_view_diff();
            }
        });
        let asks = source.asks.borrow().clone();
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].item, "edit1");
        assert_eq!(asks[0].input, edit_input);
        let state = inner
            .transcript
            .with_row("edit1", |row| match row {
                cards::Row::Tool(c) => Some(c.diff_state()),
                _ => None,
            })
            .flatten()
            .expect("state");
        assert!(state.0, "the toggle stays on");
        assert_eq!(state.2, diff_text);
        assert_eq!(state.3, "Changes this turn");
        assert_eq!(state.4.as_deref(), Some("diff"), "highlighted as a diff");

        // A reply that is an error says so instead of a diff.
        let failing = Rc::new(FakeDiffs {
            asks: RefCell::default(),
            opened: RefCell::default(),
            in_editor: RefCell::default(),
            locations: RefCell::default(),
            reply: Err("No diff is available for this edit.".to_owned()),
        });
        view.set_diff_source(failing);
        sink(&Envelope::item_started(
            "edit2",
            ItemKind::FileChange,
            "Write",
            None,
            None,
        ));
        inner.transcript.with_row("edit2", |row| {
            if let cards::Row::Tool(c) = row {
                c.click_view_diff();
            }
        });
        let state = inner
            .transcript
            .with_row("edit2", |row| match row {
                cards::Row::Tool(c) => Some(c.diff_state()),
                _ => None,
            })
            .flatten()
            .expect("state");
        assert_eq!(state.1, "No diff is available for this edit.");
        assert_eq!(state.2, "");

        // An Edit approval shows the proposed change as a diff, with the JSON behind "Show Raw";
        // a command approval keeps its command line and has neither.
        sink(
            &Envelope::new(Event::ApprovalRequested {
                tool: "Edit".into(),
                title: None,
                input: edit_input,
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("r1"),
        );
        sink(
            &Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: json!({"command": "rm -rf build"}),
                reason: None,
                options: vec![Decision::Allow, Decision::AllowAlways, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: Some("“Always allow” saves: Bash(rm -rf build) in this project".into()),
            })
            .request("r2"),
        );
        let approval = |id: &str| {
            inner
                .transcript
                .with_row(id, |row| match row {
                    cards::Row::Approval(a) => Some(a.diff_view()),
                    _ => None,
                })
                .flatten()
                .expect("approval card")
        };
        let (files, diff_visible, raw_visible, text) = approval("approval:r1");
        assert_eq!(files, "/w/src/a.rs  +1 −1");
        assert!(diff_visible && raw_visible);
        assert!(text.contains("-b\n+B\n"), "{text}");
        let (files, diff_visible, raw_visible, _) = approval("approval:r2");
        assert_eq!(files, "$ rm -rf build", "the command stays prominent");
        assert!(!diff_visible && !raw_visible);
        // "Always allow" says exactly what it would save; a card without it says nothing.
        let remembers = |id: &str| {
            inner
                .transcript
                .with_row(id, |row| match row {
                    cards::Row::Approval(a) => a.remembers_text(),
                    _ => None,
                })
                .flatten()
        };
        assert_eq!(
            remembers("approval:r2").as_deref(),
            Some("“Always allow” saves: Bash(rm -rf build) in this project")
        );
        assert_eq!(remembers("approval:r1"), None);

        // A Codex file-change approval carries no diff itself; the item it names has it.
        sink(&Envelope::item_started(
            "cx1",
            ItemKind::FileChange,
            "a.rs",
            Some(
                json!([{"path": "a.rs", "kind": {"type": "update"}, "diff": "@@ -1 +1 @@\n-o\n+n\n"}]),
            ),
            None,
        ));
        sink(
            &Envelope::new(Event::ApprovalRequested {
                tool: "file_change".into(),
                title: Some("Apply file changes".into()),
                input: json!({"itemId": "cx1", "reason": "why"}),
                reason: None,
                options: vec![Decision::Allow],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("r3")
            .item("cx1"),
        );
        let (_, diff_visible, raw_visible, text) = approval("approval:r3");
        assert!(diff_visible && raw_visible);
        assert!(text.contains("-o\n+n\n"), "{text}");

        tools.set(None);
    }

    #[derive(Default)]
    struct CountingSource {
        listeners: crate::probe::ListenerSet,
    }

    impl ModelSource for CountingSource {
        fn models(&self) -> Vec<agent_core::catalog::CatalogModel> {
            Vec::new()
        }
        fn connect_changed(&self, f: Box<dyn Fn()>) -> u64 {
            self.listeners.add(f)
        }
        fn disconnect(&self, id: u64) {
            self.listeners.remove(id);
        }
    }

    #[test]
    fn only_a_scroll_up_the_view_did_not_make_lets_go_of_the_bottom() {
        use transcript::{Look, TranscriptView as T};
        let look = |value, upper, page| Look { value, upper, page };
        // A one-line arrow-key or slow touchpad move up (well under the old 48 px slop) counts.
        assert!(T::user_moved_up(
            look(980.0, 2000.0, 600.0),
            look(1000.0, 2000.0, 600.0)
        ));
        // GTK clamping a transcript that shrank (a card collapsing) is a relayout, not the user.
        assert!(!T::user_moved_up(
            look(900.0, 1900.0, 600.0),
            look(1000.0, 2000.0, 600.0)
        ));
        // Nor is the visible height changing (the composer growing or shrinking around a send).
        assert!(!T::user_moved_up(
            look(960.0, 2000.0, 640.0),
            look(1000.0, 2000.0, 600.0)
        ));
        // Moving down, or not at all, never lets go.
        assert!(!T::user_moved_up(
            look(1000.0, 2000.0, 600.0),
            look(980.0, 2000.0, 600.0)
        ));
        assert!(!T::user_moved_up(
            look(1000.0, 2000.0, 600.0),
            look(1000.0, 2000.0, 600.0)
        ));
        // Either way counts as the user scrolling (it cancels a jump waiting for layout); a
        // relayout or no move does not.
        assert!(T::user_moved(
            look(1000.0, 2000.0, 600.0),
            look(980.0, 2000.0, 600.0)
        ));
        assert!(T::user_moved(
            look(980.0, 2000.0, 600.0),
            look(1000.0, 2000.0, 600.0)
        ));
        assert!(!T::user_moved(
            look(1100.0, 2100.0, 600.0),
            look(1000.0, 2000.0, 600.0)
        ));
        assert!(!T::user_moved(
            look(1000.0, 2000.0, 600.0),
            look(1000.0, 2000.0, 600.0)
        ));
    }

    #[test]
    fn help_lists_only_backed_builtins() {
        let claude = help_text(&agent_core::caps::Capabilities::claude(), "claude");
        assert!(claude.contains("/mcp"));
        assert!(claude.contains("/mode plan|default|accept-edits"));
        // Claude lacks only tool-server forms (Codex passes them on): no built-in is missing.
        let (claude_backed, claude_missing) = claude
            .split_once("Not available here")
            .expect("forms are explained");
        assert!(claude_missing.contains("forms from its tool servers"));
        assert!(!claude_missing.contains(" — "), "{claude_missing}");
        assert!(!claude_backed.contains("restarts"));
        let agy = help_text(&agent_core::caps::Capabilities::agy(), "Antigravity");
        let (backed, missing) = agy
            .split_once("Not available here")
            .expect("a missing section");
        assert!(!backed.contains("/mcp"));
        assert!(missing.contains("/mcp — Antigravity has no MCP panel."));
        assert!(agy.contains("Esc stops"));
    }

    /// The caps contract: every built-in that needs a capability is a working control when
    /// the agent has it, and a named, explained absence when it does not (`/help` lists it, and
    /// typing it says why instead of sending it to the agent as a prompt).
    #[test]
    fn every_capability_a_command_needs_is_a_control_or_an_explained_absence() {
        use agent_core::adapter::Driver;
        use agent_core::caps::Capabilities;
        for driver in Driver::ALL {
            let caps = Capabilities::of(driver);
            let name = driver.info().label;
            let help = help_text(&caps, name);
            let status = SessionStatus {
                driver,
                model: None,
                pending_model: None,
                effort: None,
                mode: Mode::Plan,
                running_turn: false,
                alive: true,
                capabilities: caps.clone(),
                commands: Default::default(),
                images_refused: None,
                remote: false,
            };
            for feature in agent_core::caps::Feature::ALL {
                if let Some(note) = caps.unsupported_note(feature, name) {
                    assert!(help.contains(&note), "{name} /help omits: {note}");
                }
            }
            for b in builtins() {
                let typed = format!("/{}", b.name);
                match b.feature() {
                    Some(feature) if !caps.supports(feature) => {
                        let note = caps.unsupported_note(feature, name).expect("a note");
                        assert!(help.contains(&note), "{name} /help omits: {note}");
                        assert_eq!(
                            unavailable_builtin_note(&typed, &status),
                            Some(note),
                            "{name} {typed}"
                        );
                    }
                    _ => {
                        assert!(help.contains(&format!("/{}", b.name)), "{name} {typed}");
                        assert_eq!(unavailable_builtin_note(&typed, &status), None);
                    }
                }
            }
        }
    }

    /// `/fork` is a built-in for every agent, run locally, never sent to the agent as text.
    #[test]
    fn slash_fork_is_a_local_builtin_for_every_agent() {
        use agent_core::adapter::Driver;
        for driver in Driver::ALL {
            let caps = agent_core::caps::Capabilities::of(driver);
            for typed in ["/fork", "  /fork  ", "/FORK"] {
                let line = typeahead::parse_command_line(typed, &caps).expect("a built-in");
                assert_eq!(
                    line.builtin.action,
                    BuiltinAction::Fork,
                    "{driver:?} {typed}"
                );
                assert_eq!(
                    agent_core::commands::fork_place(&line.args),
                    Some(agent_core::commands::ForkPlace::Here),
                    "no option: a fork in place, as always"
                );
            }
            let line = typeahead::parse_command_line("/fork worktree", &caps).expect("a built-in");
            assert_eq!(line.builtin.action, BuiltinAction::Fork);
            assert_eq!(
                agent_core::commands::fork_place(&line.args),
                Some(agent_core::commands::ForkPlace::Worktree)
            );
        }
    }

    /// `/compare` is a built-in for every agent, run locally, never sent to the agent as text.
    #[test]
    fn slash_compare_is_a_local_builtin_for_every_agent() {
        use agent_core::adapter::Driver;
        for driver in Driver::ALL {
            let caps = agent_core::caps::Capabilities::of(driver);
            let line = typeahead::parse_command_line("/compare", &caps).expect("a built-in");
            assert_eq!(
                line.builtin.action,
                BuiltinAction::CompareForks,
                "{driver:?}"
            );
        }
    }

    /// `/images` is a built-in for every agent, run locally, never sent to the agent as text.
    #[test]
    fn slash_images_is_a_local_builtin_for_every_agent() {
        use agent_core::adapter::Driver;
        for driver in Driver::ALL {
            let caps = agent_core::caps::Capabilities::of(driver);
            let line = typeahead::parse_command_line("/images", &caps).expect("a built-in");
            assert_eq!(line.builtin.action, BuiltinAction::OpenImages, "{driver:?}");
        }
    }

    /// `/ask` is a built-in for every agent, run locally, never sent as plain text.
    #[test]
    fn slash_ask_is_a_local_builtin_for_every_agent() {
        use agent_core::adapter::Driver;
        for driver in Driver::ALL {
            let caps = agent_core::caps::Capabilities::of(driver);
            let line =
                typeahead::parse_command_line("/ask Review diff", &caps).expect("a built-in");
            assert_eq!(line.builtin.action, BuiltinAction::AskSeveral, "{driver:?}");
            assert_eq!(line.args.trim(), "Review diff");
        }
    }

    #[test]
    fn codex_says_it_has_no_mcp_panel() {
        let status = SessionStatus {
            driver: Driver::Codex,
            model: None,
            pending_model: None,
            effort: None,
            mode: Mode::Plan,
            running_turn: false,
            alive: true,
            capabilities: agent_core::caps::Capabilities::codex(),
            commands: Default::default(),
            images_refused: None,
            remote: false,
        };
        let note = unavailable_builtin_note("/mcp", &status).expect("a note");
        assert!(note.ends_with("has no MCP panel."), "{note}");
        assert_eq!(unavailable_builtin_note("/model", &status), None);
        assert_eq!(unavailable_builtin_note("hello /mcp", &status), None);
    }

    #[test]
    fn plan_glyphs() {
        assert_eq!(step_glyph(StepStatus::Completed).0, "✓");
        assert_eq!(step_glyph(StepStatus::InProgress).1, "step-active");
    }

    #[test]
    fn approval_round_trip_through_a_fake_backend() {
        // The reducer side of an approval: sent, then resolved by the agent's echo.
        let mut t = Transcript::new();
        t.apply(
            &Envelope::new(agent_core::event::Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: serde_json::json!({"command": "ls"}),
                reason: None,
                options: vec![Decision::Allow],
                response: agent_core::event::ResponseCapability::Live,
                remembers: None,
            })
            .request("r"),
            Driver::Claude,
        );
        assert_eq!(
            t.mark_approval_sent("r", Decision::Allow),
            vec![Change::Updated("approval:r".into())]
        );
    }

    #[test]
    #[ignore = "needs a display; run alone: cargo test interruption_shelf -- --ignored"]
    fn interruption_shelf_reveals_and_collapses() {
        crate::testutil::gtk_init().expect("GTK must be available for the native gate");
        let sent = Rc::new(RefCell::new(Vec::new()));
        let shelf = interruption::InterruptionShelf::new(
            Rc::new(move |e| sent.borrow_mut().push(e)),
            |_| {},
        );
        let mut t = Transcript::new();
        shelf.update(&t);
        assert!(!shelf.revealer.reveals_child());

        t.apply(
            &Envelope::new(agent_core::event::Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: serde_json::json!({"command": "cargo check"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: agent_core::event::ResponseCapability::Live,
                remembers: None,
            })
            .request("r1"),
            Driver::Claude,
        );
        shelf.update(&t);
        assert!(shelf.revealer.reveals_child());

        t.mark_approval_sent("r1", Decision::Allow);
        shelf.update(&t);
        assert!(!shelf.revealer.reveals_child());
    }
}
