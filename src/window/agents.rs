//! The Running Agents window: every live thread and delegated worker of every app window, by
//! project folder ([`super::agents_model`]). A window of its own, modelled on the compare window:
//! it only reads, and holds itself until closed or destroyed with the window that opened it.
//!
//! Nothing polls. The supervisor tells it of each registry change
//! ([`crate::delegation::supervisor::Supervisor::watch_registry`]) and a window's sidebar
//! refresh of each thread change ([`changed`]); either schedules one redraw, which touches only
//! the rows that differ. A one-second tick runs only while the window is shown and a run is being
//! timed, to move the time labels.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Instant;

use adw::prelude::*;
use gtk4::glib;
use gtk4::subclass::prelude::ObjectSubclassIsExt;

use super::agents_model::{self as model, Group, Row, RowId};
use super::AgentTerminalWindow;

struct RowWidgets {
    row: adw::ActionRow,
    indent: gtk4::Box,
    waiting: gtk4::Label,
    time: gtk4::Label,
    shown: RefCell<Row>,
}

struct GroupWidgets {
    root: gtk4::Box,
    list: gtk4::ListBox,
}

struct Inner {
    window: adw::Window,
    title: adw::WindowTitle,
    stack: gtk4::Stack,
    content: gtk4::Box,
    groups: RefCell<HashMap<String, GroupWidgets>>,
    rows: RefCell<HashMap<RowId, RowWidgets>>,
    /// The window that opened this one, where a thread open nowhere else is shown.
    opener: glib::WeakRef<AgentTerminalWindow>,
    /// A redraw is scheduled.
    dirty: Cell<bool>,
    tick: RefCell<Option<glib::SourceId>>,
    /// What the supervisor calls; it holds this weakly.
    watcher: RefCell<Option<Rc<dyn Fn()>>>,
    /// The window's own hold on itself, let go once it is closed or destroyed.
    kept: RefCell<Option<Rc<Inner>>>,
    /// How many rows were made or rewritten.
    #[cfg(test)]
    draws: Cell<usize>,
}

thread_local! {
    static OPEN: RefCell<Weak<Inner>> = const { RefCell::new(Weak::new()) };
    /// Workers a test lists, as the supervisor would.
    #[cfg(test)]
    pub(super) static TEST_WORKERS: RefCell<Vec<model::Worker>> = const { RefCell::new(Vec::new()) };
}

/// Presents the window, opening it if it is not.
pub(super) fn show(opener: &AgentTerminalWindow) {
    if let Some(inner) = OPEN.with(|o| o.borrow().upgrade()) {
        inner.window.present();
        return;
    }
    let inner = Inner::new(opener);
    OPEN.with(|o| *o.borrow_mut() = Rc::downgrade(&inner));
    inner.redraw();
    inner.watch_supervisor();
    inner.window.present();
}

/// Something listed may have changed: redraws an open window, once for all that changes before
/// the main loop is next idle.
pub(super) fn changed() {
    let Some(inner) = OPEN.with(|o| o.borrow().upgrade()) else {
        return;
    };
    inner.schedule();
}

impl Inner {
    fn new(opener: &AgentTerminalWindow) -> Rc<Self> {
        let title = adw::WindowTitle::new("Running Agents", "");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));
        let content = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(18)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        let scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&adw::Clamp::builder().child(&content).build())
            .build();
        let empty = adw::StatusPage::builder()
            .title("No agents running")
            .description("Threads and sub-agents appear here while their agents run.")
            .build();
        let stack = gtk4::Stack::new();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&scroll, Some("list"));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&stack));
        let window = adw::Window::builder()
            .title("Running Agents")
            .default_width(640)
            .default_height(560)
            .content(&toolbar)
            .build();
        crate::dialogs::close_dialogs_on_outside_click(&window);
        let keys = gtk4::EventControllerKey::new();
        let weak_window = window.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| match weak_window.upgrade() {
            Some(window) if key == gtk4::gdk::Key::Escape => {
                window.close();
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        });
        window.add_controller(keys);
        // The window that opened this one closing takes it with it.
        let watch = RefCell::new(Some(opener.connect_destroy(glib::clone!(
            #[weak]
            window,
            move |_| window.destroy()
        ))));
        let opener_weak = opener.downgrade();
        window.connect_destroy(move |_| {
            if let (Some(opener), Some(id)) = (opener_weak.upgrade(), watch.borrow_mut().take()) {
                opener.disconnect(id);
            }
        });
        let inner = Rc::new(Self {
            window,
            title,
            stack,
            content,
            groups: RefCell::default(),
            rows: RefCell::default(),
            opener: opener.downgrade(),
            dirty: Cell::new(false),
            tick: RefCell::new(None),
            watcher: RefCell::new(None),
            kept: RefCell::new(None),
            #[cfg(test)]
            draws: Cell::new(0),
        });
        *inner.kept.borrow_mut() = Some(inner.clone());
        let release = {
            let weak = Rc::downgrade(&inner);
            move || {
                if let Some(inner) = weak.upgrade() {
                    inner.stop_tick();
                    OPEN.with(|o| *o.borrow_mut() = Weak::new());
                    let kept = inner.kept.borrow_mut().take();
                    drop(inner);
                    drop(kept);
                }
            }
        };
        let on_close = release.clone();
        inner.window.connect_close_request(move |_| {
            on_close();
            glib::Propagation::Proceed
        });
        inner.window.connect_destroy(move |_| release());
        let weak = Rc::downgrade(&inner);
        inner.window.connect_map(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.sync_tick();
            }
        });
        let weak = Rc::downgrade(&inner);
        inner.window.connect_unmap(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.stop_tick();
            }
        });
        inner
    }

    fn watch_supervisor(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let watcher: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.schedule();
            }
        });
        *self.watcher.borrow_mut() = Some(watcher.clone());
        let weak = Rc::downgrade(&watcher);
        drop(watcher);
        glib::spawn_future_local(async move {
            if let Some(supervisor) = crate::delegation::ready().await {
                supervisor.watch_registry(weak);
                // Changes made while it started were not told.
                changed();
            }
        });
    }

    fn schedule(self: &Rc<Self>) {
        if self.dirty.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.redraw();
            }
        });
    }

    fn redraw(self: &Rc<Self>) {
        self.dirty.set(false);
        let groups = collect();
        self.title.set_subtitle(&model::summary(&groups));
        self.apply(&groups);
        self.stack
            .set_visible_child_name(if groups.is_empty() { "empty" } else { "list" });
        self.sync_tick();
    }

    fn apply(self: &Rc<Self>, groups: &[Group]) {
        let focused = gtk4::prelude::RootExt::focus(&self.window);
        let mut rows = self.rows.borrow_mut();
        let mut widgets = self.groups.borrow_mut();
        let listed: HashMap<&RowId, &str> = groups
            .iter()
            .flat_map(|g| g.rows.iter().map(move |r| (&r.id, g.folder.as_str())))
            .collect();
        let mut lost_focus = false;
        // Rows gone, or now under another folder.
        rows.retain(|id, w| {
            let Some(list) = w.row.parent().and_downcast::<gtk4::ListBox>() else {
                return false;
            };
            let stays = listed
                .get(id)
                .is_some_and(|folder| widgets.get(*folder).is_some_and(|g| g.list == list));
            if !stays {
                lost_focus |= focused.as_ref().is_some_and(|f| {
                    f == w.row.upcast_ref::<gtk4::Widget>() || f.is_ancestor(&w.row)
                });
                list.remove(&w.row);
            }
            stays
        });
        widgets.retain(|folder, g| {
            let stays = groups.iter().any(|group| &group.folder == folder);
            if !stays {
                self.content.remove(&g.root);
            }
            stays
        });
        let mut before: Option<gtk4::Widget> = None;
        for group in groups {
            let g = widgets.entry(group.folder.clone()).or_insert_with(|| {
                let g = group_widgets(&group.folder);
                self.content.append(&g.root);
                g
            });
            if g.root.prev_sibling() != before {
                self.content.reorder_child_after(&g.root, before.as_ref());
            }
            before = Some(g.root.clone().upcast());
            for (at, row) in group.rows.iter().enumerate() {
                let w = rows.entry(row.id.clone()).or_insert_with(|| {
                    #[cfg(test)]
                    self.draws.set(self.draws.get() + 1);
                    let w = self.row_widgets(row);
                    write_row(&w, row);
                    w
                });
                if *w.shown.borrow() != *row {
                    #[cfg(test)]
                    self.draws.set(self.draws.get() + 1);
                    write_row(w, row);
                }
                let at = i32::try_from(at).unwrap_or(i32::MAX);
                if w.row.parent().is_none() {
                    g.list.insert(&w.row, at);
                } else if w.row.index() != at {
                    let had = w.row.has_focus();
                    g.list.remove(&w.row);
                    g.list.insert(&w.row, at);
                    if had {
                        w.row.grab_focus();
                    }
                }
            }
        }
        // The focused agent ended: the first row takes the focus.
        if lost_focus {
            if let Some(first) = groups.first().and_then(|g| g.rows.first()) {
                if let Some(w) = rows.get(&first.id) {
                    w.row.grab_focus();
                }
            }
        }
    }

    fn row_widgets(self: &Rc<Self>, row: &Row) -> RowWidgets {
        let action = adw::ActionRow::builder()
            .activatable(true)
            .use_markup(false)
            .title_lines(1)
            .build();
        let indent = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        action.add_prefix(&indent);
        let waiting = gtk4::Label::builder()
            .label("Needs you")
            .css_classes(["heading"])
            .build();
        action.add_suffix(&waiting);
        let time = gtk4::Label::builder()
            .css_classes(["dim-label", "numeric"])
            .build();
        action.add_suffix(&time);
        let weak = Rc::downgrade(self);
        let id = row.id.clone();
        action.connect_activated(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.open(&id);
            }
        });
        RowWidgets {
            row: action,
            indent,
            waiting,
            time,
            shown: RefCell::new(row.clone()),
        }
    }

    /// Shows the row's thread in its window, or its worker in that thread's inspector.
    fn open(&self, id: &RowId) {
        let (thread, worker) = match id {
            RowId::Thread(thread) => (thread, None),
            RowId::Worker { thread, worker } => (thread, Some(worker)),
        };
        if let Some(opener) = self.opener.upgrade() {
            opener.imp().show_agent(thread, worker.map(String::as_str));
        }
    }

    /// Runs the one-second tick while the window is shown and a run is timed, and only then.
    fn sync_tick(self: &Rc<Self>) {
        let timed = self.window.is_mapped()
            && self
                .rows
                .borrow()
                .values()
                .any(|w| w.shown.borrow().agent.since.is_some());
        if !timed {
            self.stop_tick();
            return;
        }
        if self.tick.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_seconds_local(1, move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            for w in inner.rows.borrow().values() {
                write_time(w, &w.shown.borrow());
            }
            glib::ControlFlow::Continue
        });
        *self.tick.borrow_mut() = Some(id);
    }

    fn stop_tick(&self) {
        if let Some(id) = self.tick.borrow_mut().take() {
            id.remove();
        }
    }
}

fn group_widgets(folder: &str) -> GroupWidgets {
    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let heading = gtk4::Label::builder()
        .label(folder)
        .xalign(0.0)
        .ellipsize(gtk4::pango::EllipsizeMode::Middle)
        .tooltip_text(folder)
        .css_classes(["heading"])
        .accessible_role(gtk4::AccessibleRole::Heading)
        .build();
    let list = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    list.update_property(&[gtk4::accessible::Property::Label(&format!(
        "Agents in {folder}"
    ))]);
    root.append(&heading);
    root.append(&list);
    GroupWidgets { root, list }
}

fn write_row(w: &RowWidgets, row: &Row) {
    w.row.set_title(&row.agent.name);
    w.row.set_subtitle(&row.detail());
    w.row
        .upcast_ref::<gtk4::ListBoxRow>()
        .update_property(&[gtk4::accessible::Property::Label(&row.accessible_name())]);
    w.indent
        .set_width_request(i32::try_from(row.depth.min(8) * 18).unwrap_or(0));
    w.waiting
        .set_visible(row.agent.state == model::AgentState::Waiting);
    *w.shown.borrow_mut() = row.clone();
    write_time(w, row);
}

fn write_time(w: &RowWidgets, row: &Row) {
    let text = row
        .agent
        .since
        .map(|since| model::run_time(Instant::now().saturating_duration_since(since).as_secs()));
    w.time.set_visible(text.is_some());
    let text = text.unwrap_or_default();
    if w.time.text() != text {
        w.time.set_text(&text);
        w.row.upcast_ref::<gtk4::ListBoxRow>().update_property(&[
            gtk4::accessible::Property::Description(&if text.is_empty() {
                text
            } else {
                format!("In this run for {text}")
            }),
        ]);
    }
}

/// What every window and the supervisor have running now.
fn collect() -> Vec<Group> {
    let roots = super::imp::all_agent_roots();
    let workers = crate::delegation::supervisor()
        .map(|s| s.live_agents())
        .unwrap_or_default();
    #[cfg(test)]
    let mut workers = workers;
    #[cfg(test)]
    workers.extend(TEST_WORKERS.with(|w| w.borrow().clone()));
    model::group(roots, workers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::availability::{AgentAvailability, Availability};
    use crate::testutil::pump_until;
    use crate::window::imp::agent_test_support::{
        new_thread, run_turn, set_waiting, shell_ready, thread_of,
    };
    use agent_core::adapter::Driver;

    fn names(inner: &Inner) -> Vec<String> {
        crate::testutil::descendants(inner.content.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<adw::ActionRow>().ok())
            .map(|row| row.title().to_string())
            .collect()
    }

    fn row(inner: &Inner, id: &RowId) -> adw::ActionRow {
        inner.rows.borrow()[id].row.clone()
    }

    fn worker(thread: &str) -> model::Worker {
        model::Worker {
            thread: thread.to_owned(),
            id: "w_workerAA".into(),
            parent: None,
            agent: model::Agent {
                name: "Reviewer".into(),
                agent: "Codex".into(),
                model: Some("model-x".into()),
                state: model::AgentState::Running,
                since: Some(Instant::now()),
            },
        }
    }

    /// Empty, listed, updated by change notifications alone, activated, and emptied again.
    #[test]
    #[ignore = "presents windows; run on a private display"]
    fn running_agents_window_follows_changes_and_opens_agents() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        let test = crate::window::imp::test_support::test_app("ca.nuvek.AgentsWindowTest", true);
        let ctx = glib::MainContext::default();
        // No agent is Ready, so no thread starts a process.
        for driver in Driver::ALL {
            AgentAvailability::shared().set(driver, Availability::Missing);
        }
        let window = crate::window::imp::test_support::test_window(&test, &ctx);
        shell_ready(&window);
        let first = new_thread(&window);
        let second = new_thread(&window);
        let (first_thread, second_thread) =
            (thread_of(&window, &first), thread_of(&window, &second));

        gtk4::gio::prelude::ActionGroupExt::activate_action(&window, "agents", None);
        let inner = OPEN.with(|o| o.borrow().upgrade()).expect("opened");
        let shown = || inner.stack.visible_child_name().unwrap_or_default();
        assert!(pump_until(&ctx, 10, || inner.window.is_mapped() && shown() == "empty"));
        assert!(inner.tick.borrow().is_none());

        run_turn(&window, &first_thread, true);
        assert!(pump_until(&ctx, 10, || shown() == "list"));
        let first_id = RowId::Thread(first_thread.clone());
        let first_row = row(&inner, &first_id);
        assert_eq!(first_row.subtitle().unwrap(), "Claude · Running");
        assert!(first_row.is_focusable());
        assert!(inner.tick.borrow().is_some(), "a run is being timed");

        let draws = inner.draws.get();
        set_waiting(&window, &first_thread, true);
        assert!(pump_until(&ctx, 10, || first_row.subtitle().unwrap()
            == "Claude · Waiting for you"));
        assert_eq!(inner.draws.get(), draws + 1);
        assert_eq!(row(&inner, &first_id), first_row, "the same widget");

        TEST_WORKERS.with(|w| w.borrow_mut().push(worker(&first_thread)));
        changed();
        assert!(pump_until(&ctx, 10, || names(&inner).len() == 2));
        assert_eq!(inner.draws.get(), draws + 2, "only the new row is drawn");
        let worker_id = RowId::Worker {
            thread: first_thread.clone(),
            worker: "w_workerAA".into(),
        };
        assert_eq!(
            row(&inner, &worker_id).subtitle().unwrap(),
            "Codex · model-x · Running"
        );

        // A thread's row brings its page forward; a worker's asks its view to inspect it.
        let tabs = window.imp().tab_view.borrow().clone().unwrap();
        assert_eq!(tabs.selected_page().as_ref(), Some(&second));
        assert!(WidgetExt::activate(&first_row));
        assert!(pump_until(&ctx, 10, || tabs.selected_page().as_ref() == Some(&first)));
        tabs.set_selected_page(&second);
        assert!(WidgetExt::activate(&row(&inner, &worker_id)));
        assert!(pump_until(&ctx, 10, || tabs.selected_page().as_ref() == Some(&first)));

        TEST_WORKERS.with(|w| w.borrow_mut().clear());
        changed();
        assert!(pump_until(&ctx, 10, || names(&inner).len() == 1));
        set_waiting(&window, &first_thread, false);
        run_turn(&window, &first_thread, false);
        assert!(pump_until(&ctx, 10, || shown() == "empty"));
        assert!(names(&inner).is_empty());
        assert!(inner.tick.borrow().is_none(), "nothing runs: no tick");
        assert_ne!(first_thread, second_thread);

        run_turn(&window, &first_thread, true);
        assert!(pump_until(&ctx, 10, || inner.tick.borrow().is_some()));
        inner.window.close();
        assert!(inner.tick.borrow().is_none());
        assert!(OPEN.with(|o| o.borrow().upgrade()).is_none());
        window.destroy();
    }
}
