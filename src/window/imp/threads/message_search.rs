use std::cell::{Cell, RefCell};

use super::*;
use crate::window::sidebar_model::{
    hit_role_label, message_hit_rows, message_status, snippet_markup, MessageHitRow,
    MessageSearch as Found, MESSAGE_HITS, MESSAGE_SEARCH_DEBOUNCE_MS, MESSAGE_SEARCH_REFRESH_MS,
};
use agent_kit::store::SearchResults;

const MESSAGES_ICON: &str = "at-chat-message-new-symbolic";
const PLACEHOLDER_MESSAGES: &str = "Search threads and messages";
const PLACEHOLDER_THREADS: &str = "Search threads";
pub(super) const OLDER_THAN_SHOWN: &str =
    "This message is older than what this thread shows, so it cannot be scrolled to";

/// The widgets and state of the sidebar's "In Messages" section.
pub(in crate::window::imp) struct MessageSearch {
    pub(super) toggle: gtk4::ToggleButton,
    pub(super) section: gtk4::Box,
    status: Label,
    list: gtk4::ListBox,
    rows: RefCell<Vec<MessageHitRow>>,
    generation: Cell<u64>,
    timer: RefCell<Option<glib::SourceId>>,
    paused: Cell<bool>,
}

impl MessageSearch {
    pub(super) fn new() -> Self {
        let toggle = gtk4::ToggleButton::builder()
            .icon_name(MESSAGES_ICON)
            .tooltip_text("Also Search Messages")
            .css_classes(["flat"])
            .valign(Align::Center)
            .build();
        toggle.update_property(&[gtk4::accessible::Property::Label("Also search messages")]);
        let header = Label::builder()
            .label("In Messages")
            .xalign(0.0)
            .css_classes(["folder-label", "caption-heading"])
            .tooltip_text("What the threads said that matches the search")
            .build();
        let status = Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .css_classes(["dim-label", "caption", "message-search-status"])
            .accessible_role(gtk4::AccessibleRole::Status)
            .build();
        let list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .css_classes(["navigation-sidebar", "message-hits"])
            .visible(false)
            .build();
        list.update_property(&[gtk4::accessible::Property::Label(
            "Messages that match the search",
        )]);
        let section = Box::builder()
            .orientation(Orientation::Vertical)
            .spacing(4)
            .margin_top(8)
            .margin_start(8)
            .margin_end(8)
            .visible(false)
            .css_classes(["message-search"])
            .build();
        section.append(&header);
        section.append(&status);
        section.append(&list);
        Self {
            toggle,
            section,
            status,
            list,
            rows: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            timer: RefCell::new(None),
            paused: Cell::new(false),
        }
    }

    /// A new search generation: the waiting search (if any) is cancelled, and any answer still
    /// on its way for an older one will be dropped.
    fn next_generation(&self) -> u64 {
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.remove();
        }
        self.paused.set(false);
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        next
    }

    /// Hides the section and forgets what it listed.
    fn clear(&self) {
        clear_rows(&self.list);
        self.rows.borrow_mut().clear();
        self.list.set_visible(false);
        self.status.set_visible(false);
        self.section.set_visible(false);
    }

    /// The (thread, item) of the hit row holding the keyboard focus, if one does.
    fn focused_hit(&self) -> Option<(String, String)> {
        let focus = self.list.root().and_then(|r| r.focus())?;
        let mut at = Some(focus);
        while let Some(widget) = at {
            if let Some(row) = widget.downcast_ref::<gtk4::ListBoxRow>() {
                if row.parent().as_ref() == Some(self.list.upcast_ref::<gtk4::Widget>()) {
                    return self.hit_at(row.index()).map(|hit| (hit.thread, hit.item));
                }
            }
            at = widget.parent();
        }
        None
    }

    /// Lists `rows` (what was `found`), with the status line for it. The same hits as shown
    /// already (a refresh while indexing that found nothing new) keep their widgets; new ones
    /// keep the keyboard focus on the hit that had it, when it is still listed.
    fn show(&self, found: Found, rows: Vec<MessageHitRow>, indexing: usize, now: i64, home: &str) {
        let unchanged = self.list.is_visible() && *self.rows.borrow() == rows;
        if !unchanged {
            let focused = self.focused_hit();
            clear_rows(&self.list);
            for row in &rows {
                self.list.append(&hit_row(row, now, home));
            }
            let refocus = focused.and_then(|(thread, item)| {
                rows.iter()
                    .position(|r| r.thread == thread && r.item == item)
            });
            if let Some(row) = refocus
                .and_then(|i| i32::try_from(i).ok())
                .and_then(|i| self.list.row_at_index(i))
            {
                row.grab_focus();
            }
        }
        self.list.set_visible(!rows.is_empty());
        match message_status(found, indexing) {
            Some(text) => {
                self.status.set_text(&text);
                self.status.set_visible(true);
            }
            None => self.status.set_visible(false),
        }
        *self.rows.borrow_mut() = rows;
        self.section.set_visible(true);
    }

    /// The hit at `index` in the list, if any.
    fn hit_at(&self, index: i32) -> Option<MessageHitRow> {
        let index = usize::try_from(index).ok()?;
        self.rows.borrow().get(index).cloned()
    }
}

/// The start-up backfill as the section reads it: whether it is still to come or running (its
/// delayed start not yet fired, or not finished), and how many threads it has still to index
/// (0 too while it is still listing them).
fn backfill_activity() -> (bool, usize) {
    let waiting = SEARCH_BACKFILL_TIMER.with(|t| t.borrow().is_some());
    SEARCH_BACKFILL.with(|b| match b.borrow().as_ref() {
        Some(b) if !b.finished() => (true, b.remaining()),
        _ => (waiting, 0),
    })
}

/// Searches the stored messages off the main thread. The writer may not have built the search
/// index yet, so it is asked for first: the read's barrier then waits for it.
pub(super) async fn find_messages(
    query: String,
    archived: bool,
) -> Option<agent_kit::store::Result<SearchResults>> {
    if let Some(writer) = store_writer() {
        writer.require_search_index();
    }
    store_job(move |s| s.search(&query, MESSAGE_HITS, archived)).await
}

/// One hit's row: its thread's title, "Archived" when it is, its age, and who said what, the
/// matched words emphasised. The thread's folder is its tooltip.
fn hit_row(hit: &MessageHitRow, now: i64, home: &str) -> gtk4::ListBoxRow {
    let top = Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(6)
        .build();
    top.append(
        &Label::builder()
            .label(&hit.title)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(["thread-title"])
            .build(),
    );
    if hit.archived {
        top.append(
            &Label::builder()
                .label("Archived")
                .css_classes(["dim-label", "caption", "message-hit-archived"])
                .build(),
        );
    }
    top.append(
        &Label::builder()
            .label(relative_time(now, hit.at))
            .css_classes(["thread-age", "dim-label", "caption"])
            .build(),
    );
    let snippet = Label::builder()
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .lines(2)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .css_classes(["caption", "message-hit-snippet"])
        .build();
    snippet.set_markup(&format!(
        "{}: {}",
        hit_role_label(&hit.role),
        snippet_markup(&hit.snippet)
    ));
    let column = Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(2)
        .css_classes(["message-hit"])
        .build();
    column.append(&top);
    column.append(&snippet);
    let row = gtk4::ListBoxRow::builder()
        .child(&column)
        .tooltip_text(crate::utils::tildify(&hit.folder, home))
        .build();
    row.update_property(&[gtk4::accessible::Property::Label(
        &hit.accessible_label(now),
    )]);
    row
}

#[cfg(test)]
thread_local! {
    static LAST_NOTE: RefCell<Option<&'static str>> = const { RefCell::new(None) };
}

/// Brings `item` into view in `view`, or says (over the transcript) that it is older than the
/// history the thread shows.
pub(super) fn jump_to_hit(view: &ChatView, item: &str) {
    if view.show_item(item) {
        return;
    }
    #[cfg(test)]
    LAST_NOTE.with(|n| *n.borrow_mut() = Some(OLDER_THAN_SHOWN));
    if let Some(overlay) = view.toast_overlay() {
        overlay.add_toast(
            adw::Toast::builder()
                .title(OLDER_THAN_SHOWN)
                .use_markup(false)
                .build(),
        );
    }
}

impl AgentTerminalWindow {
    /// Wires the section into the sidebar: a hit opens where it was said.
    pub(super) fn connect_message_search(&self, search: &MessageSearch) {
        let obj = self.obj();
        search.toggle.connect_toggled(glib::clone!(
            #[weak]
            obj,
            move |_| obj.imp().message_search_changed()
        ));
        search.section.connect_map(glib::clone!(
            #[weak]
            obj,
            move |_| {
                let imp = obj.imp();
                let paused = imp
                    .sidebar
                    .borrow()
                    .as_ref()
                    .is_some_and(|s| s.messages.paused.get());
                if paused {
                    imp.message_search_changed();
                }
            }
        ));
        search.list.connect_row_activated(glib::clone!(
            #[weak]
            obj,
            move |_, row| {
                let imp = obj.imp();
                let hit = imp
                    .sidebar
                    .borrow()
                    .as_ref()
                    .and_then(|s| s.messages.hit_at(row.index()));
                if let Some(hit) = hit {
                    imp.open_message_hit(&hit.thread, &hit.item);
                }
            }
        ));
    }

    /// What to search for changed (the entry, the toggle, Show Archived): the search runs again
    /// once typing pauses, or the section goes away when there is nothing to search for.
    pub(super) fn message_search_changed(&self) {
        self.arm_message_search(MESSAGE_SEARCH_DEBOUNCE_MS);
    }

    /// Starts a new search generation, run after `delay_ms`; with the toggle off or nothing
    /// typed, hides the section instead.
    fn arm_message_search(&self, delay_ms: u64) -> Option<u64> {
        let sidebar = self.sidebar.borrow().clone()?;
        let search = &sidebar.messages;
        let generation = search.next_generation();
        let on = search.toggle.is_active();
        sidebar.search.set_placeholder_text(Some(if on {
            PLACEHOLDER_MESSAGES
        } else {
            PLACEHOLDER_THREADS
        }));
        let words = SearchQuery::parse(&sidebar.search.text()).text();
        if !on || words.is_empty() {
            search.clear();
            return None;
        }
        if self.is_closing() {
            return None;
        }
        let obj = self.obj().downgrade();
        let timer =
            glib::timeout_add_local_once(std::time::Duration::from_millis(delay_ms), move || {
                if let Some(obj) = obj.upgrade() {
                    obj.imp().run_message_search(generation);
                }
            });
        *search.timer.borrow_mut() = Some(timer);
        Some(generation)
    }

    /// Runs search `generation` off the main thread, if it is still the newest; its answer is
    /// drawn by [`Self::message_search_landed`].
    fn run_message_search(&self, generation: u64) {
        let Some(sidebar) = self.sidebar.borrow().clone() else {
            return;
        };
        sidebar.messages.timer.borrow_mut().take();
        if self.is_closing() || sidebar.messages.generation.get() != generation {
            return;
        }
        let query = sidebar.search.text().trim().to_owned();
        let archived = self.show_archived.get();
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let found = find_messages(query, archived).await;
            if let Some(obj) = obj.upgrade() {
                obj.imp().message_search_landed(generation, found);
            }
        });
    }

    /// Draws what search `generation` found; false (nothing drawn) when a newer search has been
    /// asked for since. `None` is a store read that was not made, shown as unavailable.
    pub(super) fn message_search_landed(
        &self,
        generation: u64,
        found: Option<agent_kit::store::Result<SearchResults>>,
    ) -> bool {
        let Some(sidebar) = self.sidebar.borrow().clone() else {
            return false;
        };
        let search = &sidebar.messages;
        if search.generation.get() != generation {
            return false;
        }
        let threads = self.summaries.borrow().clone();
        let (found, rows) = match (found, threads) {
            (Some(Ok(SearchResults::Hits(_))), None) => (Found::Loading, Vec::new()),
            (Some(Ok(SearchResults::Hits(hits))), Some(threads)) => {
                let rows = message_hit_rows(hits, &threads);
                (Found::Found(rows.len()), rows)
            }
            (Some(Ok(SearchResults::Unavailable)), _) => (Found::Unavailable, Vec::new()),
            (Some(Err(e)), _) => {
                warn!("Cannot search messages: {e}");
                (Found::Unavailable, Vec::new())
            }
            (None, _) => (Found::Unavailable, Vec::new()),
        };
        let (backfilling, indexing) = backfill_activity();
        let home = env::var("HOME").unwrap_or_default();
        search.show(found, rows, indexing, sidebar_now(), &home);
        if backfilling && matches!(found, Found::Found(_)) {
            if sidebar.root.is_mapped() {
                self.arm_message_search(MESSAGE_SEARCH_REFRESH_MS);
            } else {
                search.paused.set(true);
            }
        }
        true
    }

    /// The thread list was loaded again (a thread made, renamed, archived or deleted): an
    /// active search runs again, so its hits name what is there now.
    pub(super) fn message_search_threads_changed(&self) {
        let active = self
            .sidebar
            .borrow()
            .as_ref()
            .is_some_and(|s| s.messages.section.is_visible());
        if active {
            self.message_search_changed();
        }
    }

    /// Opens (or shows) `thread` and brings its item `item` into view: at once when the thread
    /// is built, else once its build has replayed it.
    pub(super) fn open_message_hit(&self, thread: &str, item: &str) {
        if let Some(owner) = thread_owner(thread).filter(|w| w != &*self.obj()) {
            if owner.imp().is_closing() {
                self.show_toast("This thread is closing in another window");
                return;
            }
            owner.imp().open_message_hit(thread, item);
            owner.present();
            return;
        }
        let listed = self
            .summaries
            .borrow()
            .as_ref()
            .is_some_and(|list| list.iter().any(|s| s.id == thread));
        if !listed {
            self.show_toast("This thread is no longer there");
            self.message_search_changed();
            return;
        }
        if let Some(page) = self.page_of_thread(thread) {
            self.with_page_chat_mut(&page, |chat| chat.pending_jump = Some(item.to_owned()));
        }
        let Some(page) = self.open_thread(thread, true) else {
            return;
        };
        if let Some(split) = self.split_view.borrow().as_ref() {
            if split.is_collapsed() {
                split.set_show_sidebar(false);
            }
        }
        let leftover = self
            .with_page_chat_mut(&page, |chat| match &chat.view {
                Some(view) => chat.pending_jump.take().map(|item| (view.clone(), item)),
                None => {
                    chat.pending_jump = Some(item.to_owned());
                    None
                }
            })
            .flatten();
        if let Some((view, item)) = leftover {
            glib::idle_add_local_once(move || jump_to_hit(&view, &item));
        }
    }
}

#[cfg(test)]
pub(in crate::window::imp) mod tests {
    use super::*;
    use agent_core::event::{ItemKind, ItemStatus, StreamKind, TurnState};

    /// The sidebar's message search.
    fn messages(window: &crate::window::AgentTerminalWindow) -> Rc<Sidebar> {
        window.imp().sidebar.borrow().clone().expect("a sidebar")
    }

    fn reply(store: &Store, thread: &str, item: &str, text: &str) {
        let events = [
            Envelope::new(Event::ItemStarted {
                kind: ItemKind::AssistantMessage,
                title: String::new(),
                input: None,
                parent: None,
            })
            .item(item),
            Envelope::new(Event::ContentDelta {
                stream: StreamKind::Assistant,
                text: text.to_owned(),
            })
            .item(item),
            Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Completed,
                output: None,
                error: None,
            })
            .item(item),
            Envelope::turn_completed(TurnState::Completed, None),
        ];
        for env in events {
            store.append_event(thread, None, &env).expect("event");
        }
    }

    /// Runs the main loop until `done`, for at most `frames` frames of `widget`'s frame clock
    /// (kept ticking meanwhile, so a slow display only makes it take longer, never cuts it
    /// short); whether `done` came. Also bounded by a generous wall-clock limit, so a widget
    /// that is never drawn cannot hang the test.
    fn frames_until(
        widget: &impl IsA<gtk4::Widget>,
        frames: u32,
        mut done: impl FnMut() -> bool,
    ) -> bool {
        let ctx = glib::MainContext::default();
        let count = Rc::new(Cell::new(0u32));
        let seen = count.clone();
        let tick = widget.add_tick_callback(move |_, _| {
            seen.set(seen.get() + 1);
            glib::ControlFlow::Continue
        });
        let wake = glib::timeout_add_local(std::time::Duration::from_millis(50), || {
            glib::ControlFlow::Continue
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let met = loop {
            if done() {
                break true;
            }
            if count.get() >= frames || std::time::Instant::now() > deadline {
                break false;
            }
            ctx.iteration(true);
        };
        tick.remove();
        wake.remove();
        met
    }

    fn pump_until(what: &str, done: impl Fn() -> bool) {
        assert!(
            crate::testutil::pump_until(&glib::MainContext::default(), 60, done),
            "{what}"
        );
    }

    /// The whole path on the app's (in-memory) store: typing searches once typing pauses, a
    /// newer search drops an older answer, hits are drawn as escaped text, archived hits follow
    /// Show Archived, an unreadable index says so, and a hit opens its thread at the item.
    pub(crate) fn message_search_finds_and_opens_a_hit(
        window: &crate::window::AgentTerminalWindow,
    ) {
        let imp = window.imp();
        let store = app_store();
        let dir = tempfile::tempdir().expect("tmp");
        let cwd = dir.path().to_string_lossy().into_owned();
        let thread = store
            .create_thread(&cwd, Some("Deploy <notes>"))
            .expect("thread");
        reply(
            &store,
            &thread,
            "r1",
            "the <b>rollout</b> & the zebrafish step",
        );
        let archived = store.create_thread(&cwd, None).expect("thread");
        reply(&store, &archived, "r2", "an archived zebrafish");
        store.set_archived(&archived, true).expect("archive");
        for t in [&thread, &archived] {
            store
                .index_thread(t, agent_kit::store::INDEX_BUDGET)
                .expect("index");
        }
        imp.reload_summaries();
        let sidebar = messages(window);
        let search = &sidebar.messages;

        sidebar.search.set_text("zebrafish");
        imp.message_search_changed();
        assert!(!search.section.is_visible());
        assert!(search.timer.borrow().is_none(), "nothing to run");

        search.toggle.set_active(true);
        assert!(search.timer.borrow().is_some(), "waits for typing to pause");
        assert_eq!(
            sidebar.search.placeholder_text().as_deref(),
            Some(PLACEHOLDER_MESSAGES)
        );
        pump_until("the search ran and drew its hit", || {
            search.rows.borrow().len() == 1
        });
        assert!(search.section.is_visible());
        let hit = search.hit_at(0).expect("a hit");
        assert_eq!(
            (hit.thread.as_str(), hit.item.as_str()),
            (thread.as_str(), "r1")
        );
        assert_eq!(hit.title, "Deploy <notes>");
        let row = search.list.row_at_index(0).expect("a row");
        let column = row.child().expect("column");
        let snippet = column
            .last_child()
            .and_then(|w| w.downcast::<Label>().ok())
            .expect("snippet label");
        assert!(snippet.text().contains("<b>rollout</b> & the zebrafish"));
        assert!(snippet.label().contains("&lt;b&gt;rollout&lt;/b&gt; &amp;"));
        assert!(snippet.label().contains("<b>zebrafish</b>"));
        assert!(!search.status.is_visible(), "hits say it all");

        sidebar.search.set_text("nothingmatchesthis");
        let stale = search.generation.get();
        imp.message_search_changed();
        let old_hit = agent_kit::store::SearchHit {
            thread_id: thread.clone(),
            item_id: "r1".into(),
            first_seq: 1,
            role: "assistant".into(),
            at: 0,
            snippet: "zebrafish".into(),
            rank: -1.0,
            archived: false,
        };
        assert!(!imp.message_search_landed(stale, Some(Ok(SearchResults::Hits(vec![old_hit])))));
        assert!(
            search.rows.borrow().is_empty(),
            "the stale answer drew nothing"
        );
        pump_until("the newer search drew", || {
            search.status.is_visible() && search.status.text() == "No messages match."
        });
        assert!(search.section.is_visible());
        assert!(search.rows.borrow().is_empty());

        sidebar.search.set_text("zebrafish");
        imp.show_archived.set(true);
        imp.message_search_changed();
        pump_until("the archived hit is listed", || {
            search.rows.borrow().len() == 2
        });
        assert!(search.rows.borrow().iter().any(|r| r.archived));
        imp.show_archived.set(false);
        imp.message_search_changed();
        pump_until("the archived hit left", || search.rows.borrow().len() == 1);

        let current = search.generation.get();
        assert!(imp.message_search_landed(current, Some(Ok(SearchResults::Unavailable))));
        assert!(search.rows.borrow().is_empty());
        assert!(search.status.text().starts_with("Search is unavailable"));
        let current = search.generation.get();
        assert!(imp.message_search_landed(current, None));
        assert!(search.status.text().starts_with("Search is unavailable"));

        imp.message_search_changed();
        pump_until("the hit is back", || search.rows.borrow().len() == 1);
        imp.open_message_hit(&thread, "r1");
        let page = imp.page_of_thread(&thread).expect("the thread opened");
        pump_until("the thread was built", || {
            imp.with_page_chat(&page, |c| c.view.is_some())
                .unwrap_or(false)
        });
        assert_eq!(
            imp.with_page_chat(&page, |c| c.pending_jump.clone()),
            Some(None),
            "the build took the jump"
        );
        let view = imp
            .with_page_chat(&page, |c| c.view.clone())
            .flatten()
            .expect("view");
        let target = view.pending_jump_id();
        assert!(
            target.is_none() || target.as_deref() == Some("r1"),
            "{target:?}"
        );
        assert!(view.show_item("r1"), "the view holds the hit's item");
        assert!(!view.show_item("not-in-this-thread"));

        imp.open_message_hit(&thread, "r1");
        assert_eq!(
            imp.with_page_chat(&page, |c| c.pending_jump.clone()),
            Some(None),
            "a built thread needs no pending jump"
        );

        let saved = imp.summaries.borrow_mut().take();
        let current = search.generation.get();
        assert!(imp.message_search_landed(current, Some(Ok(SearchResults::Hits(Vec::new())))));
        assert_eq!(search.status.text(), "Loading threads…");
        *imp.summaries.borrow_mut() = saved;
        imp.reload_summaries();
        pump_until("the load ran the search again", || {
            search.rows.borrow().len() == 1
        });

        imp.close_row_now(&RowKey::Thread(thread.clone()));
        pump_until("the page closed", || imp.page_of_thread(&thread).is_none());
        store.delete_thread(&thread).expect("delete");
        imp.reload_summaries();
        pump_until("the deleted thread's hit left", || {
            search.rows.borrow().is_empty() && search.status.is_visible()
        });
        imp.open_message_hit(&thread, "r1");
        assert!(imp.page_of_thread(&thread).is_none());

        search.toggle.set_active(false);
        assert!(!search.section.is_visible());
        assert_eq!(
            sidebar.search.placeholder_text().as_deref(),
            Some(PLACEHOLDER_THREADS)
        );
        sidebar.search.set_text("");
        store.delete_thread(&archived).expect("delete");
        imp.reload_summaries();
    }

    /// On a shown window: a hit in a long thread (more items than the first paint builds) opens
    /// the thread on that message, never at the bottom; early and recent hits alike, whether
    /// the thread was built by the open or already was. An item the view does not hold says so.
    pub(crate) fn hits_open_at_their_message(window: &crate::window::AgentTerminalWindow) {
        const FIRST_PAINT: usize = 30;
        let imp = window.imp();
        let ctx = glib::MainContext::default();
        let store = app_store();
        let dir = tempfile::tempdir().expect("tmp");
        let cwd = dir.path().to_string_lossy().into_owned();
        let thread = store
            .create_thread(&cwd, Some("Long thread"))
            .expect("thread");
        let replies = FIRST_PAINT * 3;
        for n in 0..replies {
            let body = format!(
                "reply number{n}\n\n{}",
                "A line of the reply.\n\n".repeat(10)
            );
            reply(&store, &thread, &format!("r{n}"), &body);
        }
        store
            .index_thread(&thread, agent_kit::store::INDEX_BUDGET)
            .expect("index");
        let other = store.create_thread(&cwd, Some("Another")).expect("thread");
        reply(&store, &other, "o1", "something else");
        imp.reload_summaries();
        pump_until("the threads are listed", || {
            imp.summaries.borrow().as_ref().is_some_and(|l| {
                l.iter().any(|s| s.id == thread) && l.iter().any(|s| s.id == other)
            })
        });

        let lands = |item: &str| {
            let item = item.to_owned();
            let landed = frames_until(window, 600, || {
                let Some(view) = imp
                    .page_of_thread(&thread)
                    .and_then(|p| imp.with_page_chat(&p, |c| c.view.clone()))
                    .flatten()
                else {
                    return false;
                };
                view.pending_jump_id().is_none() && view.item_in_view(&item).0
            });
            frames_until(window, 30, || false);
            while ctx.iteration(false) {}
            let view = imp
                .page_of_thread(&thread)
                .and_then(|p| imp.with_page_chat(&p, |c| c.view.clone()))
                .flatten()
                .expect("the thread's view");
            let (shown, at_end) = view.item_in_view(&item);
            assert!(
                landed && shown,
                "{item} is on screen (landed {landed}, still shown {shown}, at the end {at_end}, \
                 jump {:?})",
                view.pending_jump_id()
            );
            at_end
        };

        let close = || {
            imp.close_row_now(&RowKey::Thread(thread.clone()));
            pump_until("the page closed", || imp.page_of_thread(&thread).is_none());
        };
        let recent = format!("r{}", replies - 8);

        imp.open_message_hit(&thread, &recent);
        imp.open_thread(&other, true);
        pump_until("the hit's thread was built out of sight", || {
            imp.page_of_thread(&thread)
                .and_then(|p| imp.with_page_chat(&p, |c| c.view.is_some()))
                .unwrap_or(false)
        });
        frames_until(window, 30, || false);
        let view_of = || {
            imp.page_of_thread(&thread)
                .and_then(|p| imp.with_page_chat(&p, |c| c.view.clone()))
                .flatten()
                .expect("the thread's view")
        };
        assert_eq!(
            view_of().pending_jump_id().as_deref(),
            Some(recent.as_str()),
            "out of sight, the jump waits for its row"
        );
        imp.open_thread(&thread, true);
        assert!(
            !lands(&recent),
            "a hit built out of sight is shown when its thread is"
        );
        close();

        imp.open_message_hit(&thread, &recent);
        assert!(
            !lands(&recent),
            "a recent hit in a fresh build is not left at the bottom"
        );
        close();
        imp.open_message_hit(&thread, "r2");
        assert!(!lands("r2"), "an early hit is not shown at the bottom");
        imp.open_message_hit(&thread, &recent);
        assert!(!lands(&recent), "a recent hit on a built thread");
        imp.open_message_hit(&thread, "r5");
        assert!(
            !lands("r5"),
            "an early hit on a built thread is not at the bottom"
        );

        imp.open_thread(&other, true);
        pump_until("the other thread is shown", || {
            imp.selected_row_key() == Some(RowKey::Thread(other.clone()))
        });
        assert!(view_of().show_item("r2"));
        assert_eq!(
            imp.page_of_thread(&thread)
                .and_then(|p| imp.with_page_chat(&p, |c| c.pending_jump.clone())),
            Some(None)
        );
        imp.open_thread(&thread, true);
        assert!(!lands("r2"), "showing the page kept the waiting jump");

        LAST_NOTE.with(|n| n.borrow_mut().take());
        imp.open_message_hit(&thread, "not-replayed");
        pump_until("the note was shown", || {
            LAST_NOTE.with(|n| *n.borrow()) == Some(OLDER_THAN_SHOWN)
        });

        imp.open_message_hit("deleted-thread", "r1");
        assert!(imp.page_of_thread("deleted-thread").is_none());
        close();
        imp.close_row_now(&RowKey::Thread(other.clone()));
        pump_until("the other page closed", || {
            imp.page_of_thread(&other).is_none()
        });
        store.delete_thread(&thread).expect("delete");
        store.delete_thread(&other).expect("delete");
    }

    #[test]
    fn snippet_markup_parses_as_pango_markup() {
        use agent_kit::store::{SNIPPET_CLOSE, SNIPPET_OPEN};
        let snippet =
            format!("<span>&nbsp; {SNIPPET_OPEN}x{SNIPPET_CLOSE} \u{7} \"q\" {SNIPPET_OPEN}");
        let markup = snippet_markup(&snippet);
        let (_, text, _) = gtk4::pango::parse_markup(&markup, '\0').expect("valid markup");
        assert_eq!(text.as_str(), "<span>&nbsp; x   \"q\" ");
    }
}
