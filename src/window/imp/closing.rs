use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk4::glib;
use tracing::{debug, error, info, warn};

use super::AgentTerminalWindow;
use crate::agent_proc::{ExitWatch, StopPhase};
use crate::chat::session::ShellWatch;

pub(super) const SHOW_AFTER: Duration = Duration::from_millis(150);
pub(super) const QUIT_NOW_AFTER: Duration = Duration::from_millis(1500);
pub(super) const CLOSE_CAP: Duration = Duration::from_secs(5);
pub(super) const SAVE_DEADLINE: Duration = Duration::from_secs(10);
pub(super) const SHELL: &str = "Shell";
const TITLE_CHARS: usize = 40;

/// Follows what the window waits for: an agent, or a command the user ran.
#[derive(Clone)]
pub(super) enum StopWatch {
    Agent(ExitWatch),
    Shell(ShellWatch),
}

impl StopWatch {
    pub(super) fn phase(&self) -> StopPhase {
        match self {
            Self::Agent(watch) => watch.phase(),
            Self::Shell(watch) => watch.phase(),
        }
    }

    /// Calls `f` after every later change of phase.
    fn connect_changed(&self, f: impl Fn() + 'static) {
        match self {
            Self::Agent(watch) => watch.connect_phase(move |_| f()),
            Self::Shell(watch) => watch.connect_changed(f),
        }
    }

    fn kill_now(&self) {
        match self {
            Self::Agent(watch) => watch.kill_now(),
            Self::Shell(watch) => watch.kill_now(),
        }
    }
}

/// One agent or shell line the window waits for.
pub(super) struct StopTarget {
    pub(super) agent: String,
    pub(super) title: String,
    pub(super) watch: StopWatch,
}

/// Builds the step line for agents in the given phases.
pub(super) fn step_line(targets: &[(&str, &str, StopPhase)]) -> String {
    let waiting: Vec<_> = targets
        .iter()
        .filter(|(_, _, phase)| *phase != StopPhase::Exited)
        .collect();
    let killing: Vec<_> = waiting
        .iter()
        .filter(|(_, _, phase)| *phase == StopPhase::Killing)
        .collect();
    let several = if waiting.iter().any(|(agent, _, _)| *agent == SHELL) {
        "processes"
    } else {
        "agents"
    };
    match (waiting.as_slice(), killing.as_slice()) {
        ([], _) => "Closing…".to_owned(),
        (_, [(agent, _, _)]) => format!("{agent} is not responding, stopping it now…"),
        (_, [_, ..]) => format!(
            "{} {several} are not responding, stopping them now…",
            killing.len()
        ),
        ([(agent, title, _)], []) if title.trim().is_empty() => format!("Stopping {agent}…"),
        ([(agent, title, _)], []) => format!("Stopping {agent} in {}…", short_title(title)),
        (_, []) => format!("Stopping {} {several}…", waiting.len()),
    }
}

/// Builds the step line shown while the store saves.
pub(super) fn saving_line(left: usize, late: bool) -> String {
    let writes = if left == 1 { "write" } else { "writes" };
    match (left, late) {
        (0, _) => "Saving threads…".to_owned(),
        (_, false) => format!("Saving threads… ({left} {writes} left)"),
        (_, true) => format!(
            "The thread store is not keeping up: {left} {writes} still waiting. \
             Quit Now leaves them unsaved."
        ),
    }
}

/// Returns `title` cut to `TITLE_CHARS`.
fn short_title(title: &str) -> String {
    let title = title.trim();
    if title.chars().count() <= TITLE_CHARS {
        return title.to_owned();
    }
    let mut cut: String = title.chars().take(TITLE_CHARS).collect();
    cut.truncate(cut.trim_end().len());
    cut
}

/// The closing screen's timers.
#[derive(Default)]
struct Timers {
    show: Option<glib::SourceId>,
    quit_now: Option<glib::SourceId>,
    cap: Option<glib::SourceId>,
}

impl Timers {
    /// The slot of the timer `pick` names.
    fn slot(&mut self, pick: TimerKind) -> &mut Option<glib::SourceId> {
        match pick {
            TimerKind::Show => &mut self.show,
            TimerKind::QuitNow => &mut self.quit_now,
            TimerKind::Cap => &mut self.cap,
        }
    }
}

#[derive(Clone, Copy)]
enum TimerKind {
    Show,
    QuitNow,
    Cap,
}

/// The closing screen and what it waits on. Held by the window until it goes.
pub(super) struct Closing {
    targets: Vec<StopTarget>,
    started: Instant,
    page: gtk4::WindowHandle,
    animation: super::pack_animation::PackAnimation,
    step: gtk4::Label,
    quit_now: gtk4::Revealer,
    content: RefCell<Option<gtk4::Widget>>,
    key_block: RefCell<Option<gtk4::EventControllerKey>>,
    timers: RefCell<Timers>,
    saving: Cell<bool>,
    finished: Cell<bool>,
    window: glib::WeakRef<super::super::AgentTerminalWindow>,
}

impl Closing {
    fn new(window: &super::super::AgentTerminalWindow, targets: Vec<StopTarget>) -> Rc<Self> {
        let animation = super::pack_animation::PackAnimation::new();
        let step = gtk4::Label::builder()
            .wrap(true)
            .justify(gtk4::Justification::Center)
            .max_width_chars(48)
            .css_classes(["closing-step"])
            .accessible_role(gtk4::AccessibleRole::Status)
            .build();
        let quit_button = gtk4::Button::builder()
            .label("Quit Now")
            .halign(gtk4::Align::Center)
            .css_classes(["flat", "closing-quit"])
            .tooltip_text("Stop what is still running at once and close")
            .build();
        let quit_now = gtk4::Revealer::builder()
            .transition_type(gtk4::RevealerTransitionType::Crossfade)
            .transition_duration(250)
            .child(&quit_button)
            .build();
        quit_button.set_can_target(false);
        quit_button.set_can_focus(false);
        let status = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(14)
            .halign(gtk4::Align::Center)
            .valign(gtk4::Align::Center)
            .build();
        status.append(animation.widget());
        status.append(&step);
        status.append(&quit_now);
        let page = gtk4::WindowHandle::builder()
            .child(&status)
            .hexpand(true)
            .vexpand(true)
            .css_classes(["closing-screen"])
            .build();
        let closing = Rc::new(Self {
            targets,
            started: Instant::now(),
            page,
            animation,
            step,
            quit_now,
            content: RefCell::new(None),
            key_block: RefCell::new(None),
            timers: RefCell::new(Timers::default()),
            saving: Cell::new(false),
            finished: Cell::new(false),
            window: window.downgrade(),
        });
        let weak = Rc::downgrade(&closing);
        quit_button.connect_clicked(move |_| {
            if let Some(closing) = weak.upgrade() {
                let pending = super::threads::store_writes_pending();
                if pending > 0 {
                    warn!(pending, "close: Quit Now with store writes still queued");
                } else {
                    info!("close: Quit Now");
                }
                closing.kill_all();
                closing.finish();
            }
        });
        closing
    }

    /// Says the current step, and closes once nothing is left to wait for.
    fn update(&self) {
        let phases: Vec<(&str, &str, StopPhase)> = self
            .targets
            .iter()
            .map(|t| (t.agent.as_str(), t.title.as_str(), t.watch.phase()))
            .collect();
        let line = step_line(&phases);
        if !self.saving.get() && self.step.text().as_str() != line {
            self.step.set_text(&line);
        }
        if phases.iter().all(|(_, _, p)| *p == StopPhase::Exited) {
            self.save_then_finish();
        }
    }

    /// Finishes closing once the store writer has committed the last events.
    fn save_then_finish(&self) {
        let Some(writer) = super::threads::store_writer().filter(|w| w.pending() > 0) else {
            self.finish();
            return;
        };
        if self.saving.replace(true) {
            return;
        }
        debug!(
            pending = writer.pending(),
            "close: waiting for the store to save"
        );
        self.step.set_text("Saving threads…");
        let started = Instant::now();
        let ticker = self.window.clone();
        glib::timeout_add_local(Duration::from_secs(1), move || {
            let closing = ticker
                .upgrade()
                .and_then(|w| w.imp().closing.borrow().clone());
            let Some(closing) = closing.filter(|c| !c.finished.get()) else {
                return glib::ControlFlow::Break;
            };
            let left = super::threads::store_writes_pending();
            let line = saving_line(left, started.elapsed() >= SAVE_DEADLINE);
            if closing.step.text().as_str() != line {
                closing.step.set_text(&line);
            }
            if started.elapsed() >= SAVE_DEADLINE {
                closing.offer_quit_now();
                if let Some(button) = closing.quit_now.child() {
                    if !button.has_css_class("suggested-action") {
                        warn!(left, "close: the store is not keeping up; Quit Now offered");
                        button.add_css_class("suggested-action");
                    }
                }
            }
            glib::ControlFlow::Continue
        });
        let window = self.window.clone();
        let barrier = writer.barrier();
        glib::spawn_future_local(async move {
            let saved = gtk4::gio::spawn_blocking(move || barrier.recv().is_ok())
                .await
                .unwrap_or(false);
            if !saved {
                error!("close: the store writer stopped before it had saved everything");
            }
            let closing = window
                .upgrade()
                .and_then(|w| w.imp().closing.borrow().clone());
            if let Some(closing) = closing {
                closing.finish();
            }
        });
    }

    fn kill_all(&self) {
        for target in &self.targets {
            target.watch.kill_now();
        }
    }

    /// Puts the closing screen up in place of the window's content.
    fn show(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if self.finished.get() {
            return;
        }
        self.content.replace(window.content());
        window.set_content(Some(&self.page));
        if let Some(keys) = self.key_block.take() {
            window.remove_controller(&keys);
        }
        debug!(
            ms = self.started.elapsed().as_millis(),
            animated = self.animation.is_playing(),
            "close: showing the closing screen"
        );
    }

    fn offer_quit_now(&self) {
        if let Some(button) = self.quit_now.child() {
            button.set_can_target(true);
            button.set_can_focus(true);
        }
        self.quit_now.set_reveal_child(true);
    }

    /// Closes the window for good.
    fn finish(&self) {
        if self.finished.replace(true) {
            return;
        }
        let Timers {
            show,
            quit_now,
            cap,
        } = self.timers.take();
        for timer in [show, quit_now, cap].into_iter().flatten() {
            timer.remove();
        }
        info!(
            ms = self.started.elapsed().as_millis(),
            "close: agents stopped, closing the window"
        );
        let window = self.window.clone();
        glib::idle_add_local_once(move || {
            let Some(window) = window.upgrade() else {
                return;
            };
            window.imp().close_done.set(true);
            window.close();
        });
    }
}

impl AgentTerminalWindow {
    /// The window is waiting for its agents to exit before it goes.
    pub(in crate::window) fn is_closing(&self) -> bool {
        self.closing_started.get()
    }

    /// Waits for `targets` to exit before the window closes.
    pub(super) fn begin_closing(&self, targets: Vec<StopTarget>) {
        self.closing_started.set(true);
        self.flush_agent_edits();
        self.flush_pending_save();
        let window = self.obj();
        info!(count = targets.len(), "close: waiting for agents to exit");
        for name in window.list_actions() {
            if let Some(action) = window
                .lookup_action(&name)
                .and_downcast::<gtk4::gio::SimpleAction>()
            {
                action.set_enabled(false);
            }
        }
        if let Some(content) = window.content() {
            content.set_can_target(false);
        }
        GtkWindowExt::set_focus(&*window, None::<&gtk4::Widget>);
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        keys.connect_key_pressed(|_, _, _, _| glib::Propagation::Stop);
        window.add_controller(keys.clone());

        let closing = Closing::new(&window, targets);
        closing.key_block.replace(Some(keys));
        for target in &closing.targets {
            let weak = Rc::downgrade(&closing);
            target.watch.connect_changed(move || {
                if let Some(closing) = weak.upgrade() {
                    closing.update();
                }
            });
        }
        let timer = |kind: TimerKind, after: Duration, f: fn(&Closing)| {
            let weak = Rc::downgrade(&closing);
            let id = glib::timeout_add_local_once(after, move || {
                if let Some(closing) = weak.upgrade() {
                    closing.timers.borrow_mut().slot(kind).take();
                    f(&closing);
                }
            });
            *closing.timers.borrow_mut().slot(kind) = Some(id);
        };
        timer(TimerKind::Show, SHOW_AFTER, Closing::show);
        timer(TimerKind::QuitNow, QUIT_NOW_AFTER, Closing::offer_quit_now);
        timer(TimerKind::Cap, CLOSE_CAP, |closing| {
            warn!("close: agents still running at the cap; killing them");
            closing.kill_all();
            closing.save_then_finish();
        });
        self.closing.replace(Some(closing.clone()));
        closing.update();
    }

    /// Returns stand-in agents for the closing demo.
    pub(super) fn demo_stop_targets(&self) -> Vec<StopTarget> {
        #[cfg(not(test))]
        let wanted = crate::chat::view::demo::demo_threads_requested()
            && std::env::var("AGENT_TERMINAL_DEMO_SCENE").is_ok_and(|s| s.trim() == "closing");
        #[cfg(test)]
        let wanted = false;
        if !wanted {
            return Vec::new();
        }
        let labels: Vec<(String, String)> = self
            .tabs
            .borrow()
            .iter()
            .filter_map(|t| t.chat.as_ref())
            .take(2)
            .map(|c| (c.slot.driver().info().label.to_owned(), c.title.clone()))
            .collect();
        labels
            .into_iter()
            .filter_map(|(agent, title)| {
                stubborn_process()
                    .map(|watch| StopTarget {
                        agent,
                        title,
                        watch: StopWatch::Agent(watch),
                    })
                    .map_err(|e| warn!(error = %e, "closing demo: no stand-in agent"))
                    .ok()
            })
            .collect()
    }
}

/// Starts a stand-in agent that ignores SIGTERM.
pub(super) fn stubborn_process() -> Result<ExitWatch, String> {
    let spec = crate::agent_proc::SpawnSpec {
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "trap '' TERM; echo ready; exec sleep 30".into(),
        ],
        ..Default::default()
    };
    let held: Rc<RefCell<Option<crate::agent_proc::AgentProcess>>> = Rc::default();
    let on_ready = held.clone();
    let process = crate::agent_proc::AgentProcess::spawn(
        &spec,
        move |_| drop(on_ready.borrow_mut().take()),
        |_| {},
        |_| {},
    )?;
    let watch = process.exit_watch();
    held.replace(Some(process));
    Ok(watch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use StopPhase::{Exited, Killing, Running, Stopping};

    #[test]
    fn the_step_line_names_the_one_agent_and_thread_it_waits_on() {
        assert_eq!(
            step_line(&[("Codex", "Atomic config writes", Stopping)]),
            "Stopping Codex in Atomic config writes…"
        );
        assert_eq!(step_line(&[("Claude", "  ", Running)]), "Stopping Claude…");
        assert_eq!(
            step_line(&[
                ("Claude", "Done", Exited),
                ("Codex", "Atomic config writes", Stopping)
            ]),
            "Stopping Codex in Atomic config writes…"
        );
    }

    #[test]
    fn the_step_line_counts_several_and_says_when_one_is_killed() {
        assert_eq!(
            step_line(&[("Claude", "a", Stopping), ("Codex", "b", Stopping)]),
            "Stopping 2 agents…"
        );
        assert_eq!(
            step_line(&[("Claude", "a", Exited), ("Codex", "b", Killing)]),
            "Codex is not responding, stopping it now…"
        );
        assert_eq!(
            step_line(&[("Claude", "a", Killing), ("Codex", "b", Killing)]),
            "2 agents are not responding, stopping them now…"
        );
        assert_eq!(
            step_line(&[("Claude", "a", Stopping), (SHELL, "a", Stopping)]),
            "Stopping 2 processes…"
        );
        assert_eq!(step_line(&[("Claude", "a", Exited)]), "Closing…");
        assert_eq!(step_line(&[]), "Closing…");
    }

    type Window = super::super::super::AgentTerminalWindow;

    fn new_window(app: &adw::Application, ctx: &glib::MainContext) -> Window {
        let window = Window::new(app);
        window.set_default_size(720, 520);
        window.present();
        crate::testutil::settle(ctx);
        window
    }

    fn is_open(app: &adw::Application, window: &Window) -> bool {
        app.windows()
            .iter()
            .any(|w| w == window.upcast_ref::<gtk4::Window>())
    }

    /// Queues a stand-in agent for the next close.
    fn add_stubborn_agent(window: &Window, agent: &str, title: &str) -> ExitWatch {
        let watch = stubborn_process().expect("a stand-in agent");
        window.imp().test_stops.borrow_mut().push(StopTarget {
            agent: agent.into(),
            title: title.into(),
            watch: StopWatch::Agent(watch.clone()),
        });
        watch
    }

    fn step_text(window: &Window) -> String {
        window
            .imp()
            .closing
            .borrow()
            .as_ref()
            .map(|c| c.step.text().to_string())
            .unwrap_or_default()
    }

    /// Checks the close path end to end on a real window.
    #[test]
    #[ignore = "native GTK window; run alone in an isolated display"]
    fn native_closing_waits_for_agents_then_closes() {
        crate::testutil::gtk_init().expect("GTK must be available for the native gate");
        crate::testutil::adw_init().expect("libadwaita init");
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.Closing", false);
        let _hold = app.hold();
        let ctx = glib::MainContext::default();

        let window = new_window(&app, &ctx);
        window.close();
        assert!(window.imp().closing.borrow().is_none());
        assert!(!is_open(&app, &window), "closed at once");

        let window = new_window(&app, &ctx);
        let watch = add_stubborn_agent(&window, "Codex", "Atomic config writes");
        let started = Instant::now();
        window.close();
        assert!(is_open(&app, &window), "waits for the agent");
        assert_eq!(
            step_text(&window),
            "Stopping Codex in Atomic config writes…"
        );
        assert!(window
            .imp()
            .closing
            .borrow()
            .as_ref()
            .is_some_and(|c| c.step.accessible_role() == gtk4::AccessibleRole::Status));
        assert!(
            window
                .lookup_action("new-tab")
                .is_some_and(|a| !a.is_enabled()),
            "no new thread can start while closing"
        );
        window.close();
        assert!(is_open(&app, &window));
        let shown = crate::testutil::pump_until(&ctx, 2, || {
            window
                .content()
                .is_some_and(|c| c.has_css_class("closing-screen"))
        });
        assert!(
            shown,
            "content: {:?}, closing: {}",
            window.content().map(|c| c.type_().name()),
            window.imp().closing.borrow().is_some()
        );
        let playing = |window: &Window| {
            window
                .imp()
                .closing
                .borrow()
                .as_ref()
                .is_some_and(|c| c.animation.is_playing())
        };
        assert!(playing(&window), "the icon packs itself up while it waits");
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "closing-stopping");
        assert!(
            crate::testutil::pump_until(&ctx, 5, || step_text(&window).contains("not responding")
                || !is_open(&app, &window)),
            "never said it was killing the agent"
        );
        assert!(crate::testutil::pump_until(&ctx, 5, || !is_open(
            &app, &window
        )));
        assert_eq!(watch.phase(), StopPhase::Exited);
        let waited = started.elapsed();
        assert!(
            waited < CLOSE_CAP + Duration::from_secs(1),
            "waited {waited:?}"
        );

        let settings = gtk4::Settings::default().expect("GTK settings");
        settings.set_gtk_enable_animations(false);
        let window = new_window(&app, &ctx);
        let first = add_stubborn_agent(&window, "Claude", "Closing animation");
        let second = add_stubborn_agent(&window, "Codex", "");
        window.close();
        assert_eq!(step_text(&window), "Stopping 2 agents…");
        let revealed = || {
            window
                .imp()
                .closing
                .borrow()
                .as_ref()
                .is_some_and(|c| c.quit_now.reveals_child())
        };
        assert!(!revealed(), "Quit Now waits a moment");
        assert!(crate::testutil::pump_until(&ctx, 3, revealed));
        assert!(!playing(&window), "no motion when animations are off");
        assert_eq!(step_text(&window), "Stopping 2 agents…");
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "closing-quit-now");
        let button = window
            .imp()
            .closing
            .borrow()
            .as_ref()
            .and_then(|c| c.quit_now.child())
            .and_downcast::<gtk4::Button>()
            .expect("the Quit Now button");
        let clicked = Instant::now();
        button.emit_clicked();
        assert!(crate::testutil::pump_until(&ctx, 2, || !is_open(
            &app, &window
        )));
        assert!(crate::testutil::pump_until(&ctx, 2, || {
            first.phase() == StopPhase::Exited && second.phase() == StopPhase::Exited
        }));
        assert!(
            clicked.elapsed() < Duration::from_secs(2),
            "Quit Now waited out the grace"
        );
        assert_eq!(crate::agent_proc::live_agents(), 0);
        let quit = Instant::now();
        crate::agent_proc::terminate_all();
        assert!(quit.elapsed() < Duration::from_millis(500));
    }

    /// Checks that the window waits, without blocking, for a command that ignores SIGTERM.
    #[test]
    #[ignore = "native GTK window; run alone in an isolated display"]
    fn native_closing_waits_for_a_shell_line_until_it_is_dead() {
        use crate::chat::ChatBackend;
        crate::testutil::gtk_init().expect("GTK must be available for the native gate");
        crate::testutil::adw_init().expect("libadwaita init");
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.ClosingShell", false);
        let _hold = app.hold();
        let ctx = glib::MainContext::default();
        let dir = tempfile::tempdir().expect("tmp");
        let gate = dir.path().join("gate");
        let made = std::process::Command::new("mkfifo").arg(&gate).status();
        assert!(made.expect("mkfifo").success());

        let window = new_window(&app, &ctx);
        let session = window.imp().open_idle_thread(&dir.path().to_string_lossy());
        session
            .run_shell_line("trap '' TERM; echo $$ > gate; while :; do sleep 600; done")
            .expect("started");
        let leader = std::fs::read_to_string(&gate).expect("gate");
        let running = || {
            std::fs::read_to_string(format!("/proc/{}/stat", leader.trim()))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        assert!(crate::testutil::pump_until(&ctx, 10, || session
            .exit_watches()
            .is_empty()));
        assert_eq!(session.shell_watches().len(), 1);
        window.imp().close_confirmed.set(true);
        window.close();
        assert!(running(), "closing did not wait on the main thread");
        assert!(is_open(&app, &window), "the window waits for the command");
        let step = step_text(&window);
        assert!(step.starts_with("Stopping Shell"), "{step}");
        assert!(crate::testutil::pump_until(&ctx, 30, || !is_open(
            &app, &window
        )));
        assert!(!running(), "the command outlived the window");
    }

    #[test]
    fn the_saving_line_counts_what_is_left_and_says_when_it_is_late() {
        assert_eq!(saving_line(0, false), "Saving threads…");
        assert_eq!(saving_line(1, false), "Saving threads… (1 write left)");
        assert_eq!(saving_line(12, false), "Saving threads… (12 writes left)");
        assert!(saving_line(12, true).contains("12 writes still waiting"));
        assert!(saving_line(12, true).contains("Quit Now leaves them unsaved"));
    }

    #[test]
    fn a_long_title_is_cut_short() {
        let line = step_line(&[("Claude", &"word ".repeat(30), Stopping)]);
        assert!(line.starts_with("Stopping Claude in word word"));
        assert!(line.chars().count() < 70, "{line}");
        assert!(line.ends_with("word…") && !line.ends_with("……"), "{line}");
        assert_eq!(short_title("Short"), "Short");
    }
}
