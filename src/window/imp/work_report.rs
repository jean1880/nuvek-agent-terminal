use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::subclass::prelude::*;
use agent_core::redact::redact;
use agent_kit::branch_work::read_branches;
use gtk4::glib;

use super::threads::{off_main, store_job};
use super::AgentTerminalWindow;
use crate::window::agents_model::AgentState;
use crate::window::work_report_model::{
    days, report, Clock, Day, Item, Link, Live, Report, Section, Waiting, DEFAULT_DAY, DEFAULT_HOUR,
};
use crate::window::Generation;

const GIT_WAIT: Duration = Duration::from_secs(10);
const UNREAD: &str = "The thread store could not be read.";

type Window = super::super::AgentTerminalWindow;

fn clock() -> Clock {
    Clock {
        now_ms: super::diffs::now_ms(),
        zone: glib::TimeZone::local(),
    }
}

/// Notes what every window and the supervisor know of their agents now.
fn live() -> Live {
    let mut live = Live::default();
    for root in super::all_agent_roots() {
        if root.agent.state == AgentState::Waiting {
            live.waiting.push(Waiting {
                thread: root.thread.clone(),
                worker: None,
                title: root.agent.name,
            });
        }
        live.threads.insert(root.thread, root.agent.state);
    }
    let workers = crate::delegation::supervisor().map(|s| s.live_agents());
    for worker in workers.into_iter().flatten() {
        if worker.agent.state == AgentState::Waiting {
            live.waiting.push(Waiting {
                thread: worker.thread,
                worker: Some(worker.id.clone()),
                title: worker.agent.name,
            });
        }
        live.workers.insert(worker.id, worker.agent.state);
    }
    live
}

/// Reads the report off the main thread, or says why it cannot.
async fn read(since_ms: i64) -> Result<Report, String> {
    let live = live();
    let work = match store_job(move |s| s.work_since(since_ms)).await {
        Some(Ok(work)) => work,
        Some(Err(why)) => return Err(why.to_string()),
        None => return Err(UNREAD.to_owned()),
    };
    off_main("reading the work report", move || {
        let mut work = work;
        read_branches(&mut work, Instant::now() + GIT_WAIT);
        Ok(report(work, &live, since_ms, &clock()))
    })
    .await
}

/// The open report.
struct View {
    window: glib::WeakRef<Window>,
    dialog: glib::WeakRef<adw::Dialog>,
    days: Vec<Day>,
    day: gtk4::DropDown,
    hour: gtk4::DropDown,
    copy: gtk4::Button,
    headline: gtk4::Label,
    facts: gtk4::Label,
    message: adw::StatusPage,
    stack: gtk4::Stack,
    list: gtk4::Box,
    scroller: gtk4::ScrolledWindow,
    toasts: adw::ToastOverlay,
    asked: Generation,
    shown: RefCell<Option<Report>>,
}

fn drop_down(words: &[&str], selected: usize, name: &str) -> gtk4::DropDown {
    let choice = gtk4::DropDown::from_strings(words);
    choice.set_selected(u32::try_from(selected).unwrap_or(0));
    choice.set_tooltip_text(Some(name));
    choice.update_property(&[gtk4::accessible::Property::Label(name)]);
    choice
}

fn icon_button(icon: &str, name: &str) -> gtk4::Button {
    let button = gtk4::Button::builder()
        .icon_name(icon)
        .tooltip_text(name)
        .build();
    button.update_property(&[gtk4::accessible::Property::Label(name)]);
    button
}

impl AgentTerminalWindow {
    /// Shows what agents and merge queues did since a time the user can change.
    pub(super) fn show_work_report(&self) {
        let dialog = adw::Dialog::builder()
            .title("Work Report")
            .content_width(720)
            .content_height(680)
            .build();
        let now = clock();
        let days = days(now.now_ms, &now.zone);
        let labels: Vec<&str> = days.iter().map(|day| day.label.as_str()).collect();
        let hours: Vec<String> = (0..24).map(|hour| format!("{hour:02}:00")).collect();
        let hours: Vec<&str> = hours.iter().map(String::as_str).collect();
        let day = drop_down(&labels, DEFAULT_DAY, "First day of the report");
        let hour = drop_down(&hours, DEFAULT_HOUR, "Hour the report starts at");

        let refresh = icon_button("at-view-refresh-symbolic", "Read Again");
        let copy = icon_button("at-edit-copy-symbolic", "Copy Report as Text");
        copy.set_sensitive(false);
        let header = adw::HeaderBar::new();
        header.pack_start(&refresh);
        header.pack_start(&copy);

        let since = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        since.append(&gtk4::Label::new(Some("Since")));
        since.append(&day);
        since.append(&hour);
        let headline = gtk4::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .accessible_role(gtk4::AccessibleRole::Status)
            .css_classes(["title-4"])
            .build();
        let facts = gtk4::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build();
        let top = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(18)
            .margin_end(18)
            .build();
        top.append(&since);
        top.append(&headline);
        top.append(&facts);

        let list = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(18)
            .margin_top(6)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        let message = adw::StatusPage::new();
        let spinner = gtk4::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .halign(gtk4::Align::Center)
            .valign(gtk4::Align::Center)
            .build();
        spinner.update_property(&[gtk4::accessible::Property::Label("Reading the report")]);
        let stack = gtk4::Stack::new();
        stack.add_named(&spinner, Some("reading"));
        stack.add_named(&message, Some("message"));
        stack.add_named(&scroller, Some("list"));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&top);
        toolbar.set_content(Some(&toasts));
        dialog.set_child(Some(&toolbar));

        let view = Rc::new(View {
            window: self.obj().downgrade(),
            dialog: dialog.downgrade(),
            days,
            day,
            hour,
            copy,
            headline,
            facts,
            message,
            stack,
            list,
            scroller,
            toasts,
            asked: Generation::new(),
            shown: RefCell::new(None),
        });
        for choice in [&view.day, &view.hour] {
            let weak = Rc::downgrade(&view);
            choice.connect_selected_notify(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.read();
                }
            });
        }
        let weak = Rc::downgrade(&view);
        refresh.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.read();
            }
        });
        let weak = Rc::downgrade(&view);
        view.copy.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.copy_text();
            }
        });
        view.read();
        let kept = RefCell::new(Some(view));
        dialog.connect_closed(move |_| {
            kept.borrow_mut().take();
        });
        dialog.present(Some(&*self.obj()));
    }

    /// Opens what a row of the report names.
    fn follow(&self, link: &Link) {
        match link {
            Link::MergeQueue => self.show_merge_queue(),
            Link::Thread { thread, .. } if self.summary_of(thread).is_none() => {
                self.show_toast("This thread was deleted");
            }
            Link::Thread { thread, worker } => self.show_agent(thread, worker.as_deref()),
        }
    }
}

impl View {
    /// Returns the chosen start of the report.
    fn since(&self) -> Option<i64> {
        let day = self.days.get(self.day.selected() as usize)?;
        day.at(self.hour.selected() as usize, &glib::TimeZone::local())
    }

    /// Reads the report from the chosen time on and shows it, unless a newer one was asked for meanwhile.
    fn read(self: &Rc<Self>) {
        let asked = self.asked.next();
        let Some(since) = self.since() else {
            self.say("Work Report Unknown", "The chosen time could not be read.");
            return;
        };
        if since > clock().now_ms {
            self.say("Still to Come", "Choose a time in the past.");
            return;
        }
        if self.shown.borrow().is_none() {
            self.stack.set_visible_child_name("reading");
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let read = read(since).await;
            let Some(view) = weak.upgrade().filter(|v| v.asked.is_current(asked)) else {
                return;
            };
            match read {
                Ok(report) => view.show(report),
                Err(why) => view.say("Work Report Unknown", &redact(&why)),
            }
        });
    }

    /// Shows a message instead of a report.
    fn say(&self, title: &str, why: &str) {
        self.shown.take();
        self.copy.set_sensitive(false);
        self.headline.set_visible(false);
        self.facts.set_visible(false);
        self.message.set_title(title);
        self.message
            .set_description(Some(&glib::markup_escape_text(why)));
        self.stack.set_visible_child_name("message");
    }

    fn show(self: &Rc<Self>, report: Report) {
        self.headline.set_visible(!report.is_empty());
        self.headline.set_text(&report.headline);
        self.facts.set_visible(true);
        self.facts
            .set_text(&format!("{} · {}", report.since, report.tokens));
        while let Some(old) = self.list.first_child() {
            self.list.remove(&old);
        }
        let (before, after) = report.around_collected();
        for section in before {
            self.list.append(&self.section(section));
        }
        if !report.collected.is_empty() {
            self.list.append(&collecting(&report));
        }
        for section in after {
            self.list.append(&self.section(section));
        }
        self.scroller.vadjustment().set_value(0.0);
        if report.is_empty() {
            self.message.set_title("Nothing to Report");
            self.message
                .set_description(Some(&glib::markup_escape_text(&report.headline)));
        }
        let page = if report.is_empty() { "message" } else { "list" };
        self.stack.set_visible_child_name(page);
        self.copy.set_sensitive(true);
        *self.shown.borrow_mut() = Some(report);
    }

    fn section(self: &Rc<Self>, section: &Section) -> adw::PreferencesGroup {
        let group = adw::PreferencesGroup::builder()
            .title(format!("{} ({})", section.title, section.items.len()))
            .build();
        for item in &section.items {
            group.add(&self.row(item));
        }
        group
    }

    /// Builds an item's row, which opens what it is about.
    fn row(self: &Rc<Self>, item: &Item) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(&item.title)
            .subtitle(item.detail())
            .build();
        row.upcast_ref::<gtk4::ListBoxRow>()
            .update_property(&[gtk4::accessible::Property::Label(&item.spoken())]);
        if let Some(tokens) = &item.tokens {
            let tokens = gtk4::Label::builder()
                .label(tokens)
                .css_classes(["dim-label", "numeric", "caption"])
                .build();
            row.add_suffix(&tokens);
        }
        let Some(link) = item.link.clone() else {
            return row;
        };
        row.add_suffix(&gtk4::Image::from_icon_name("at-go-next-symbolic"));
        row.set_activatable(true);
        row.set_tooltip_text(Some(match link {
            Link::Thread { .. } => "Open Thread",
            Link::MergeQueue => "Open Merge Queue",
        }));
        let weak = Rc::downgrade(self);
        row.connect_activated(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if let Some(dialog) = view.dialog.upgrade() {
                dialog.close();
            }
            if let Some(window) = view.window.upgrade() {
                window.imp().follow(&link);
            }
        });
        row
    }

    fn copy_text(&self) {
        let text = self.shown.borrow().as_ref().map(Report::text);
        if let (Some(text), Some(window)) = (text, self.window.upgrade()) {
            window.clipboard().set_text(&text);
            self.toasts.add_toast(adw::Toast::new("Report copied"));
        }
    }
}

/// Builds the list of collecting branches with their test results.
fn collecting(report: &Report) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title("Collecting Branches")
        .build();
    for branch in &report.collected {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(&branch.title)
            .subtitle(&branch.result)
            .build();
        group.add(&row);
    }
    group
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use agent_core::event::{Envelope, Event, TurnState, Usage};
    use agent_kit::store::{thread_worktree_key, MergeQueueSettings, MergeState, Store};
    use agent_kit::worktree::WorktreeInfo;

    use super::super::test_support::{test_app, test_window, TestApp};
    use super::super::threads::agent_test_support::shell_ready;
    use super::super::threads::tests::InstalledStore;
    use super::*;
    use crate::config::{ThemeChoice, ThemePair};
    use crate::testutil::{find_all, label_texts, pump_until, pump_until_dialog_open, settle};

    /// A window over a store of its own with made-up work.
    struct Stage {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        installed: InstalledStore,
        _app: TestApp,
        ctx: glib::MainContext,
        window: Window,
    }

    impl Stage {
        fn new(id: &str) -> Self {
            crate::testutil::gtk_init().expect("GTK");
            assert!(crate::icons::register());
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let installed = InstalledStore::at(root.join("threads.db"));
            let app = test_app(id, true);
            let ctx = glib::MainContext::default();
            let window = test_window(&app, &ctx);
            window.present();
            shell_ready(&window);
            Self {
                _tmp: tmp,
                root,
                installed,
                _app: app,
                ctx,
                window,
            }
        }

        fn store(&self) -> &Store {
            &self.installed.reader
        }

        fn queue(&self) -> String {
            let settings = MergeQueueSettings {
                repo: self.root.join("project"),
                collecting: "sprint".into(),
                test_command: "make test".into(),
                timeout_secs: 60,
                readable: Vec::new(),
                resolver: None,
            };
            self.store().save_merge_queue(&settings).unwrap()
        }

        /// Adds a worktree thread whose turn ended, with the tokens it reported.
        fn thread(
            &self,
            title: &str,
            branch: &str,
            state: TurnState,
            tokens: Option<u64>,
        ) -> String {
            let store = self.store();
            let thread = store.create_thread("/nowhere", Some(title)).unwrap();
            let info = WorktreeInfo {
                path: self.root.join(branch),
                branch: branch.into(),
                main_toplevel: self.root.join("project"),
                base: Some("main".into()),
            };
            let json = serde_json::to_string(&info).unwrap();
            store
                .set_meta(&thread_worktree_key(&thread), &json)
                .unwrap();
            let usage = tokens.map(|n| Usage {
                input_tokens: Some(n),
                ..Usage::default()
            });
            for event in [
                Event::TurnStarted { model: None },
                Event::TurnCompleted {
                    state,
                    usage,
                    cost_usd: None,
                    error: (state == TurnState::Failed).then(|| "the quota ran out".to_owned()),
                    model: None,
                    billing: None,
                },
            ] {
                store
                    .append_event(&thread, None, &Envelope::new(event))
                    .unwrap();
            }
            thread
        }

        fn merge(&self, queue: &str, branch: &str, state: Option<MergeState>) {
            let store = self.store();
            let id = store.enqueue_merge(queue, branch, "aaa").unwrap();
            match state {
                None => {}
                Some(MergeState::Merged) => {
                    store.start_merge_tests(id, "b", "m", "make test").unwrap();
                    store.pass_merge_tests(id, "").unwrap();
                    store.finish_merged(id).unwrap();
                }
                Some(state) => store
                    .finish_unmoved(id, state, "bbb", Some(1), "output")
                    .unwrap(),
            }
        }

        fn open(&self) -> adw::Dialog {
            gtk4::gio::prelude::ActionGroupExt::activate_action(&self.window, "work-report", None);
            assert!(pump_until(&self.ctx, 10, || self
                .window
                .visible_dialog()
                .is_some()));
            let dialog = self.window.visible_dialog().unwrap();
            assert!(pump_until_dialog_open(&self.ctx, &dialog, 10));
            dialog
        }

        fn capture(&self, name: &str) {
            for (theme, suffix) in [
                (ThemeChoice::AgentTerminal, ""),
                (ThemeChoice::AgentTerminalLight, "-light"),
            ] {
                crate::palette::apply(theme, ThemePair::default());
                settle(&self.ctx);
                let name = format!("work-report-{name}{suffix}");
                crate::testutil::capture_window(self.window.upcast_ref(), &name);
            }
            crate::palette::apply(ThemeChoice::AgentTerminal, ThemePair::default());
        }

        fn end(self, dialog: &adw::Dialog) {
            dialog.force_close();
            self.window.destroy();
        }
    }

    fn rows(dialog: &adw::Dialog) -> Vec<adw::ActionRow> {
        find_all::<adw::ActionRow>(dialog.upcast_ref())
    }

    fn says(dialog: &adw::Dialog, part: &str) -> bool {
        let texts = label_texts(dialog.upcast_ref());
        texts.iter().any(|text| text.contains(part))
    }

    fn named(dialog: &adw::Dialog, tooltip: &str) -> gtk4::Button {
        find_all::<gtk4::Button>(dialog.upcast_ref())
            .into_iter()
            .find(|b| b.tooltip_text().as_deref() == Some(tooltip))
            .unwrap()
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn the_report_puts_what_needs_the_user_first_and_its_rows_open_their_threads() {
        let stage = Stage::new("org.test.WorkReportFull");
        let queue = stage.queue();
        let done = TurnState::Completed;
        stage.thread("Add the export dialog", "export", done, Some(182_000));
        stage.merge(&queue, "export", Some(MergeState::Merged));
        let aside = stage.thread("Speed up the search", "search", done, Some(96_500));
        stage.merge(&queue, "search", Some(MergeState::TestsFailed));
        stage.thread("Fix the focus order", "focus", done, None);
        stage.merge(&queue, "focus", None);
        stage.thread(
            "Translate the menus",
            "menus",
            TurnState::Failed,
            Some(4_200),
        );
        stage.thread("Tidy the icons", "icons", done, Some(12_000));
        stage.merge(&queue, "by-hand", Some(MergeState::Conflict));

        let dialog = stage.open();
        assert!(pump_until(&stage.ctx, 20, || says(&dialog, "need you")));
        let shown = rows(&dialog);
        let titles: Vec<String> = shown.iter().map(|row| row.title().into()).collect();
        assert_eq!(
            titles,
            [
                "Speed up the search",
                "by-hand",
                "Translate the menus",
                "project → sprint",
                "Tidy the icons",
                "Fix the focus order",
                "Add the export dialog",
            ]
        );
        assert!(says(
            &dialog,
            "3 need you · 1 merged · 2 set aside · 1 not started"
        ));
        assert!(says(&dialog, "unknown for 2 tasks"));
        let spoken = "Speed up the search. Set aside: the tests failed (exit code 1). 96.5k tokens";
        assert!(crate::testutil::has_accessible_label(
            shown[0].upcast_ref(),
            spoken
        ));
        assert!(crate::testutil::icon_only_without_label(dialog.upcast_ref()).is_empty());
        assert!(!shown[1].is_activatable(), "no thread is known for it");
        stage.capture("full");

        named(&dialog, "Copy Report as Text").emit_clicked();
        let copied = stage
            .ctx
            .block_on(stage.window.clipboard().read_text_future());
        let copied = copied.unwrap().unwrap();
        assert!(
            copied.starts_with("Work Report\nSince yesterday 18:00"),
            "{copied}"
        );
        assert!(copied.contains("- by-hand: Set aside: it conflicts with sprint"));

        assert!(shown[0].grab_focus());
        assert!(WidgetExt::activate(&shown[0]));
        assert!(pump_until(&stage.ctx, 10, || stage
            .window
            .visible_dialog()
            .is_none()));
        let imp = stage.window.imp();
        assert!(pump_until(&stage.ctx, 10, || imp.selected_page().and_then(
            |page| imp.with_page_chat(&page, |chat| chat.thread.clone())
        ) == Some(aside.clone())));
        stage.end(&dialog);
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn an_empty_night_a_time_to_come_and_a_store_that_cannot_be_read_each_say_so() {
        let stage = Stage::new("org.test.WorkReportEmpty");
        let dialog = stage.open();
        assert!(pump_until(&stage.ctx, 20, || says(
            &dialog,
            "Nothing to Report"
        )));
        assert!(says(
            &dialog,
            "No sub-agent or worktree thread worked, and no branch was queued, since yesterday 18:00."
        ));
        assert!(says(&dialog, "Tokens used by these tasks: none"));
        assert!(named(&dialog, "Copy Report as Text").is_sensitive());
        stage.capture("empty");

        stage.thread("Late", "late", TurnState::Completed, None);
        named(&dialog, "Read Again").emit_clicked();
        assert!(pump_until(&stage.ctx, 20, || rows(&dialog).len() == 1));

        stage
            .installed
            .read_from(stage.root.join("threads.db/none"));
        named(&dialog, "Read Again").emit_clicked();
        assert!(pump_until(&stage.ctx, 20, || says(
            &dialog,
            "Work Report Unknown"
        )));
        assert!(!named(&dialog, "Copy Report as Text").is_sensitive());
        stage.installed.read_from(stage.root.join("threads.db"));
        named(&dialog, "Read Again").emit_clicked();
        assert!(pump_until(&stage.ctx, 20, || rows(&dialog)
            .first()
            .is_some_and(WidgetExt::is_mapped)));
        stage.end(&dialog);
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn only_the_newest_asked_for_report_is_shown_and_a_closed_one_is_let_go() {
        let stage = Stage::new("org.test.WorkReportLate");
        let dialog = stage.open();
        assert!(pump_until(&stage.ctx, 20, || says(
            &dialog,
            "Nothing to Report"
        )));
        let choices = find_all::<gtk4::DropDown>(dialog.upcast_ref());
        let (held, free) = std::sync::mpsc::channel::<()>();
        let _ = stage.installed.writer.call_result("hold", move |_| {
            let _ = free.recv();
            Ok(())
        });
        choices[1].set_selected(3);
        choices[0].set_selected(4);
        drop(held);
        let days = days(clock().now_ms, &glib::TimeZone::local());
        let since = days[4].at(3, &glib::TimeZone::local()).unwrap();
        let wanted = format!("Since {}", clock().time(since));
        assert!(pump_until(&stage.ctx, 20, || says(&dialog, &wanted)));
        settle(&stage.ctx);
        assert!(says(&dialog, &wanted));

        let (held, free) = std::sync::mpsc::channel::<()>();
        let _ = stage.installed.writer.call_result("hold", move |_| {
            let _ = free.recv();
            Ok(())
        });
        named(&dialog, "Read Again").emit_clicked();
        let weak = dialog.downgrade();
        dialog.force_close();
        drop((dialog, choices));
        assert!(pump_until(&stage.ctx, 10, || weak.upgrade().is_none()));
        drop(held);
        settle(&stage.ctx);
        assert!(stage.window.visible_dialog().is_none());
        stage.window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn fifty_tasks_are_listed_and_a_thread_deleted_since_says_so() {
        let stage = Stage::new("org.test.WorkReportFifty");
        let queue = stage.queue();
        let states = [
            Some(MergeState::Merged),
            Some(MergeState::Merged),
            Some(MergeState::Merged),
            Some(MergeState::Conflict),
            None,
        ];
        let mut threads = Vec::new();
        for n in 0..50 {
            let branch = format!("task-{n:02}");
            let title = format!("Task {n:02} of the night");
            threads.push(stage.thread(&title, &branch, TurnState::Completed, Some(n * 1_000)));
            stage.merge(&queue, &branch, states[n as usize % states.len()]);
        }
        let dialog = stage.open();
        assert!(pump_until(&stage.ctx, 20, || rows(&dialog).len() == 51));
        assert!(says(
            &dialog,
            "10 need you · 30 merged · 10 set aside · 10 not started"
        ));
        stage.capture("fifty");

        let first = rows(&dialog).remove(0);
        assert_eq!(first.title(), "Task 03 of the night");
        stage.store().delete_thread(&threads[3]).unwrap();
        stage.window.imp().summaries.take();
        assert!(WidgetExt::activate(&first));
        let imp = stage.window.imp();
        assert!(pump_until(&stage.ctx, 10, || imp
            .test_toasts
            .borrow()
            .iter()
            .any(
                |toast| toast.title().as_deref() == Some("This thread was deleted")
            )));
        stage.end(&dialog);
    }
}
