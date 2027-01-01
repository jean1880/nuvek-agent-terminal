use super::*;
use gtk4::graphene::Point;

const CODE: &str = "Prior to the code.\n\n\
    ```rust\na\na much longer line of code\nend\n```\n\nAfter the code.";
const TABLE: &str = "Before.\n\n| Name | Size |\n|---|---|\n| 漢字 | 1 |\n| b | 22 |\n\nAfter.";
const TABLE_TEXT: &str = "Name\tSize\n漢字\t1\nb\t22";
const DIFF: &str = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n";

/// A source that answers every card with one diff.
struct OneDiff;

impl DiffSource for OneDiff {
    fn load(&self, _ask: DiffAsk, done: Box<dyn FnOnce(crate::chat::DiffReply)>) {
        done(Ok(agent_kit::filediff::Shown {
            text: DIFF.to_owned(),
            origin: agent_kit::filediff::Origin::Checkpoint,
            omitted_lines: 0,
            clipped: false,
            files: vec!["src/a.rs".to_owned()],
            root: Some("/w".into()),
        }));
    }
    fn open_external(&self, _ask: DiffAsk) {}
    fn open_in_editor(&self, _ask: DiffAsk, _parent: gtk4::Widget) {}
    fn open_location(&self, _location: agent_kit::editor::Location, _parent: gtk4::Widget) {}
}

/// Returns the text view under `root` that shows `needle`.
fn code_view(root: &gtk4::Widget, needle: &str) -> gtk4::TextView {
    descendants(root)
        .into_iter()
        .filter(|w| w.is_mapped())
        .filter_map(|w| w.downcast::<gtk4::TextView>().ok())
        .find(|v| {
            let (start, end) = v.buffer().bounds();
            v.buffer().text(&start, &end, true).contains(needle)
        })
        .unwrap_or_else(|| panic!("no text view shows {needle:?}"))
}

/// Returns the point just before character `at` of line `line` of `view`, `right` pixels on.
fn code_point(view: &gtk4::TextView, line: i32, at: i32, right: f64) -> At {
    let mut iter = view.buffer().iter_at_line(line).expect("the line");
    iter.forward_chars(at);
    let spot = view.iter_location(&iter);
    let (x, y) = view.buffer_to_window_coords(
        gtk4::TextWindowType::Widget,
        spot.x(),
        spot.y() + spot.height() / 2,
    );
    (view.clone().upcast(), f64::from(x) + right, f64::from(y))
}

/// Returns the middle of `widget`.
fn middle(widget: &impl IsA<gtk4::Widget>) -> At {
    let widget = widget.clone().upcast::<gtk4::Widget>();
    let (x, y) = (widget.width(), widget.height());
    (widget, f64::from(x) / 2.0, f64::from(y) / 2.0)
}

fn numbered(count: usize) -> Vec<Envelope> {
    (0..count)
        .flat_map(|n| reply(&format!("m{n}"), &format!("Message number {n} of many")))
        .collect()
}

impl Stage {
    /// Shows `count` numbered messages once the window's rows are built.
    fn numbered(count: usize) -> Option<Self> {
        let stage = Self::new(900, &numbered(count))?;
        let first = format!("m{}", count.saturating_sub(150));
        assert!(pump_until(&stage.ctx, 20, || {
            stage.inner().transcript.with_row(&first, |_| ()).is_some()
        }));
        settle(&stage.ctx);
        settle(&stage.ctx);
        Some(stage)
    }

    fn primary(&self) -> String {
        self.ctx
            .block_on(self.window.primary_clipboard().read_text_future())
            .ok()
            .flatten()
            .map(String::from)
            .unwrap_or_default()
    }

    /// Clicks an entry of the menu a secondary click at `at` opens.
    fn choose_copy(&self, at: &At) {
        self.go(at);
        self.hands.button(3, true);
        self.hands.button(3, false);
        settle(&self.ctx);
        let copy = descendants(&self.root())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk4::Button>().ok())
            .find(|b| b.is_mapped() && b.label().as_deref() == Some("Copy"))
            .expect("the menu's Copy");
        assert!(copy.is_sensitive(), "nothing to copy");
        let hit = Rc::new(Cell::new(false));
        copy.connect_clicked({
            let hit = hit.clone();
            move |_| hit.set(true)
        });
        self.click(&(at.0.clone(), at.1 + 30.0, at.2 + 25.0));
        assert!(hit.get(), "the click missed the menu's Copy");
    }
}

/// Checks that the blank space beside a short code line belongs to that line.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_blank_space_beside_code_is_its_own_line() {
    let Some(stage) = Stage::new(900, &reply("a1", CODE)) else {
        return;
    };
    let beside = code_point(&code_view(&stage.root(), "longer"), 0, 1, 150.0);
    stage.drag(&beside, &stage.after("After"));
    assert_eq!(
        stage.text().as_deref(),
        Some("\na much longer line of code\nend\n\nAfter"),
        "from beside the first line"
    );
    stage.drag(&stage.before("to the code."), &beside);
    assert_eq!(
        stage.text().as_deref(),
        Some("to the code.\n\na"),
        "to beside the first line"
    );
    stage.close();
}

/// Checks that a drag ends when another window takes the focus while the view scrolls.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_drag_ends_when_the_window_loses_the_focus() {
    let Some(stage) = Stage::numbered(400) else {
        return;
    };
    let other = gtk4::Window::new();
    other.set_default_size(100, 100);
    other.present();
    assert!(pump_until(&stage.ctx, 5, || other.is_mapped()));
    stage.hands.focus();
    assert!(pump_until(&stage.ctx, 5, || stage.window.is_active()));
    let (_, adjustment) = stage.inner().transcript.scroll_parts();
    let start = adjustment.value();
    let from = stage.after("Message number 399");
    stage.hold(&from, &(stage.root(), from.1, -30.0));
    assert!(pump_until(&stage.ctx, 10, || adjustment.value() < start - 200.0));

    XKeyboard::open(&other).expect("a second window").focus();
    assert!(pump_until(&stage.ctx, 5, || !stage.window.is_active()));
    let (left, text) = (adjustment.value(), stage.text());
    assert!(
        !pump_until(&stage.ctx, 1, || (adjustment.value() - left).abs() > 1.0),
        "it scrolled on in the background"
    );
    assert!(!stage.inner().transcript.is_held(), "the rows are held");
    assert!(text.is_some(), "what was selected stays");
    stage.go(&(stage.root(), 200.0, 200.0));
    assert_eq!(stage.text(), text, "the pointer still selects");
    stage.hands.button(1, false);
    stage.close();
    other.destroy();
}

/// Checks that Escape ends a drag for good.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_escape_ends_a_drag() {
    let Some(stage) = Stage::new(900, &conversation()) else {
        return;
    };
    stage.hold(&stage.before("did we see"), &stage.after("First para"));
    assert!(stage.text().is_some());
    stage.hands.tap(keysym::ESCAPE, false);
    settle(&stage.ctx);
    assert_eq!(stage.text(), None);
    assert!(!stage.inner().transcript.is_held(), "the rows are held");
    stage.go(&stage.after("The last"));
    assert_eq!(stage.text(), None, "the next move brought it back");
    stage.hands.button(1, false);
    settle(&stage.ctx);
    assert_eq!(stage.text(), None);
    stage.drag(&stage.before("did we see"), &stage.after("First para"));
    assert!(stage.text().is_some(), "a new drag selects again");

    stage.hold(
        &stage.before("paragraph with"),
        &stage.after("paragraph wi"),
    );
    assert_eq!(stage.text(), None, "one label selects by itself");
    assert!(stage.inner().transcript.is_held(), "the rows are not held");
    stage.hands.tap(keysym::ESCAPE, false);
    settle(&stage.ctx);
    assert!(!stage.inner().transcript.is_held(), "the rows are held");
    stage.hands.button(1, false);
    settle(&stage.ctx);
    stage.close();
}

/// Checks that a press outside a selection clears it and still reaches its target.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_press_elsewhere_clears_the_selection() {
    let Some(stage) = Stage::new(900, &conversation()) else {
        return;
    };
    let (from, to) = (stage.before("did we see"), stage.after("First para"));
    stage.drag(&from, &to);
    let text = stage.text().expect("a selection");
    stage.choose_copy(&stage.before("Thanks"));
    assert_eq!(stage.clipboard(), text, "the menu copies the selection");
    assert_eq!(stage.text().as_deref(), Some(text.as_str()));

    let composer = descendants(stage.view.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::TextView>().ok())
        .find(|v| v.is_mapped() && v.is_editable())
        .expect("the composer");
    stage.click(&middle(&composer));
    assert!(composer.has_focus(), "the click reached the composer");
    assert_eq!(stage.text(), None, "the composer's click left it");
    assert!(stage.selection().marked().is_empty());
    assert_eq!(
        stage.inner().transcript.selected_text(usize::MAX),
        Some(text),
        "a saved prompt can still take it"
    );

    stage.drag(&from, &to);
    let block = code_view(&stage.root(), "fn main")
        .ancestor(gtk4::ScrolledWindow::static_type())
        .and_then(|scroller| scroller.parent())
        .expect("the code block");
    let copy = descendants(&block)
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::Button>().ok())
        .find(|b| b.is_mapped())
        .expect("a code block's Copy");
    stage.click(&middle(&copy));
    assert_eq!(stage.clipboard(), "fn main() {\n    run();\n}");
    assert_eq!(stage.text(), None, "a button's click left it");
    assert_eq!(stage.inner().transcript.selected_text(usize::MAX), None);
    stage.close();
}

/// Checks that a selection inside one table is copied as cells.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_selection_inside_a_table_copies_cells() {
    let Some(stage) = Stage::new(900, &reply("a1", TABLE)) else {
        return;
    };
    let table = code_view(&stage.root(), "漢字");
    let last = table.buffer().line_count() - 1;
    let (from, to) = (
        code_point(&table, 0, 0, 0.0),
        code_point(&table, last, 0, 300.0),
    );
    stage.drag(&from, &to);
    stage.control('c');
    assert_eq!(stage.clipboard(), TABLE_TEXT);
    assert_eq!(stage.primary(), TABLE_TEXT);
    stage.window.clipboard().set_text("");
    stage.choose_copy(&code_point(&table, 0, 2, 0.0));
    assert_eq!(stage.clipboard(), TABLE_TEXT, "by the menu");
    stage.go(&code_point(&table, 0, 2, 0.0));
    stage.press_twice();
    stage.control('c');
    assert_eq!(stage.clipboard(), "Name", "a double click's word");

    stage.hands.tap(keysym::ESCAPE, false);
    settle(&stage.ctx);
    table.grab_focus();
    let (start, end) = table.buffer().bounds();
    table.buffer().select_range(&start, &end);
    stage.control('c');
    assert_eq!(stage.clipboard(), TABLE_TEXT, "selected with the keyboard");

    stage.hands.tap(keysym::ESCAPE, false);
    settle(&stage.ctx);
    stage.window.clipboard().set_text("");
    table.grab_focus();
    table.buffer().select_range(&start, &end);
    stage.choose_copy(&code_point(&table, 0, 2, 0.0));
    assert_eq!(
        stage.clipboard(),
        TABLE_TEXT,
        "selected with the keyboard, copied by the menu"
    );
    stage.close();
}

/// Checks that a middle click never pastes an earlier selection.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_long_selection_replaces_what_a_middle_click_pastes() {
    let Some(stage) = Stage::numbered(400) else {
        return;
    };
    stage.drag(
        &stage.before("Message number 398"),
        &stage.after("Message number 399"),
    );
    let small = stage.text().expect("a selection");
    assert_eq!(stage.primary(), small);
    let read = stage.inner().model.borrow().positions_read();
    stage.drag(
        &stage.before("Message number 396"),
        &stage.after("Message number 399"),
    );
    assert_eq!(
        stage.inner().model.borrow().positions_read(),
        read,
        "a drag reads no position again"
    );
    stage.control('a');
    assert_ne!(stage.primary(), small, "the earlier selection is pasted");
    assert!(pump_until(&stage.ctx, 20, || {
        let text = stage.primary();
        text.starts_with("Claude\nMessage number 0 of many")
            && text.ends_with("Message number 399 of many")
    }));
    stage.close();
}

/// Checks that a code block's language is selected, and copied only from a drag that ends in it.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_code_blocks_language_is_selectable() {
    let Some(stage) = Stage::new(900, &reply("a1", CODE)) else {
        return;
    };
    stage.drag(&stage.before("rust"), &stage.after("After"));
    assert_eq!(
        stage.text().as_deref(),
        Some("rust\na\na much longer line of code\nend\n\nAfter")
    );
    stage.drag(&stage.before("to the code."), &stage.after("rust"));
    assert_eq!(stage.text().as_deref(), Some("to the code.\n\nrust"));
    stage.go(&stage.after("ru"));
    stage.press_twice();
    assert_eq!(stage.text().as_deref(), Some("rust"));
    stage.drag(&stage.before("to the code."), &stage.after("After"));
    assert_eq!(
        stage.text().as_deref(),
        Some("to the code.\n\na\na much longer line of code\nend\n\nAfter"),
        "passed over"
    );
    stage.close();
}

/// Checks that a row kept above the window for its focus is selected in its own place.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_the_pinned_row_is_selectable() {
    let Some(stage) = Stage::numbered(100) else {
        return;
    };
    stage.before("Message number 0 of").0.grab_focus();
    let sink = stage.view.sink();
    for env in numbered(400).drain(200..) {
        sink(&env);
    }
    settle(&stage.ctx);
    let built = |id: &str| stage.inner().transcript.with_row(id, |_| ()).is_some();
    assert!(built("m0") && !built("m1"), "the row is not pinned");
    let (_, adjustment) = stage.inner().transcript.scroll_parts();
    adjustment.set_value(3.0);
    settle(&stage.ctx);
    let row = stage
        .inner()
        .transcript
        .with_row("m0", |row| row.widget())
        .expect("the pinned row");
    let name = descendants(&row)
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::Label>().ok())
        .find(|l| l.is_mapped() && l.text() == "Claude")
        .expect("the row's name");
    stage.drag(
        &(name.clone().upcast(), 1.0, f64::from(name.height()) / 2.0),
        &stage.after("number 0"),
    );
    let text = stage.text().expect("a selection in the pinned row");
    assert_eq!(text, "Claude\nMessage number 0");
    assert!(!stage.selection().marked().is_empty(), "no highlight");
    stage.close();
}

/// Checks that a drag through a diff copies its lines.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_diff_is_selected_and_commented_on() {
    let Some(stage) = Stage::new(900, &reply("a1", "Prior to the diff.")) else {
        return;
    };
    stage.view.set_diff_source(Rc::new(OneDiff));
    let sink = stage.view.sink();
    sink(&item_started(
        "edit",
        ItemKind::FileChange,
        "Write",
        serde_json::json!({"file_path": "/w/src/a.rs", "content": "a\nB\nc\n"}),
    ));
    for env in reply("a2", "After the diff.") {
        sink(&env);
    }
    stage.inner().transcript.with_row("edit", |row| {
        if let cards::Row::Tool(card) = row {
            card.click_view_diff();
        }
    });
    let shown = || {
        descendants(&stage.root())
            .into_iter()
            .any(|w| w.is_mapped() && w.has_css_class("diff-view") && w.height() > 50)
    };
    assert!(pump_until(&stage.ctx, 5, shown));
    settle(&stage.ctx);
    stage.drag(&stage.before("to the diff."), &stage.after("After"));
    let text = stage.text().expect("a selection");
    assert!(
        text.starts_with("to the diff.")
            && text.contains(DIFF.trim_end())
            && text.ends_with("After"),
        "{text:?}"
    );
    let diff = code_view(&stage.root(), "+B");
    stage.drag(&stage.before("to the diff."), &code_point(&diff, 4, 2, 0.0));
    let text = stage.text().expect("into the diff");
    assert!(text.ends_with("@@ -1,3 +1,3 @@\n a\n-b"), "{text:?}");

    stage.drag(&code_point(&diff, 4, 0, 1.0), &code_point(&diff, 5, 2, 0.0));
    assert_eq!(stage.text(), None, "the diff selects by itself");
    let button = descendants(&stage.root())
        .into_iter()
        .find(|w| w.is_mapped() && w.has_css_class("diff-comment-button"))
        .expect("the Comment button");
    assert!(button.is_sensitive(), "nothing to comment on");
    stage.click(&middle(&button));
    let editor = || {
        descendants(&stage.root())
            .into_iter()
            .filter(|w| w.is::<gtk4::Popover>() && w.is_mapped())
            .flat_map(|w| crate::testutil::label_texts(&w))
            .any(|text| text.starts_with("Comment on a.rs"))
    };
    assert!(pump_until(&stage.ctx, 5, editor), "no comment was started");
    stage.close();
}

/// Checks that three clicks select a line.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_triple_click_selects_a_line() {
    let Some(stage) = Stage::new(900, &reply("a1", "One two three.")) else {
        return;
    };
    let thrice = |at: &At| {
        stage.go(at);
        stage.press_times(3);
    };
    thrice(&stage.after("One t"));
    assert_eq!(
        transcript_selection(&stage.root()).as_deref(),
        Some("One two three.")
    );
    thrice(&stage.after("Cla"));
    assert_eq!(stage.text().as_deref(), Some("Claude"));
    stage.close();
}

/// Checks that right-to-left text in code is highlighted where it is drawn.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_right_to_left_code_is_marked_where_it_is() {
    let code = "Before.\n\n```text\nlet s = \"שלום עולם\"; // done\n```";
    let Some(stage) = Stage::new(900, &reply("a1", code)) else {
        return;
    };
    let view = code_view(&stage.root(), "שלום");
    let place = |at: i32| {
        let spot = view.iter_location(&view.buffer().iter_at_offset(at));
        let (x, y) = view.buffer_to_window_coords(gtk4::TextWindowType::Widget, spot.x(), spot.y());
        let mid = Point::new(
            x as f32 + spot.width() as f32 / 2.0,
            y as f32 + spot.height() as f32 / 2.0,
        );
        view.compute_point(stage.selection().marks(), &mid)
            .expect("a point")
    };
    for to in [4, 12, 20] {
        stage.drag(&stage.before("Before"), &code_point(&view, 0, to, 0.0));
        let text = stage.text().expect("a selection");
        let picked = text
            .strip_prefix("Before.\n\n")
            .map_or(0, |code| code.chars().count() as i32);
        assert!(picked > 0, "{text:?}");
        let marks = stage.selection().marked();
        for at in 0..view.buffer().char_count() {
            let at_mark = marks.iter().any(|m| m.contains_point(&place(at)));
            assert_eq!(at_mark, at < picked, "character {at} of {picked}");
        }
    }
    stage.close();
}

/// Checks that a sub-agent's new step is shown while the main loop is never idle.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_sub_agent_step_is_shown_while_the_main_loop_is_busy() {
    let history = [item_started(
        "agent",
        ItemKind::Subagent,
        "Explore",
        serde_json::json!({"description": "Find it", "prompt": "Look for the writers"}),
    )];
    let Some(stage) = Stage::new(900, &history) else {
        return;
    };
    stage.inner().open_subagent("agent");
    let panel = stage
        .inner()
        .subagent_panel
        .borrow()
        .clone()
        .expect("the page");
    let page: gtk4::Widget = panel.dialog().clone().upcast();
    assert!(pump_until(&stage.ctx, 5, || page.is_mapped()));
    settle(&stage.ctx);
    let busy = glib::idle_add_local_full(glib::Priority::from(150), || glib::ControlFlow::Continue);
    let sink = stage.view.sink();
    sink(&Envelope::item_started(
        "late",
        ItemKind::AssistantMessage,
        "",
        None,
        Some("agent"),
    ));
    sink(&Envelope::snapshot(
        "late",
        StreamKind::Assistant,
        "A late step",
    ));
    let shown = || {
        descendants(&page)
            .into_iter()
            .filter_map(|w| w.downcast::<gtk4::Label>().ok())
            .any(|l| l.text().contains("A late step"))
    };
    for _ in 0..50 {
        stage.ctx.iteration(false);
    }
    assert!(shown(), "the step waited for an idle loop");
    busy.remove();
    stage.close();
}

/// Checks that a sub-agent's page stays put while the pointer selects in it.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_the_sub_agent_page_stays_put_during_a_drag() {
    let step = |n: usize| {
        let id = format!("s{n}");
        [
            Envelope::item_started(&id, ItemKind::AssistantMessage, "", None, Some("agent")),
            Envelope::snapshot(&id, StreamKind::Assistant, format!("Step number {n} here")),
        ]
    };
    let mut history = vec![item_started(
        "agent",
        ItemKind::Subagent,
        "Explore",
        serde_json::json!({"description": "Find it", "prompt": "Look for the writers"}),
    )];
    history.extend((0..30).flat_map(step));
    let Some(mut stage) = Stage::new(900, &history) else {
        return;
    };
    stage.inner().open_subagent("agent");
    let panel = stage
        .inner()
        .subagent_panel
        .borrow()
        .clone()
        .expect("the page");
    let page: gtk4::Widget = panel.dialog().clone().upcast();
    assert!(pump_until(&stage.ctx, 5, || page.is_mapped()));
    settle(&stage.ctx);
    let chat = stage.window.clone();
    if let Some(own) = page.root().and_downcast::<gtk4::Window>() {
        stage.hands = XKeyboard::open(&own).expect("a pointer on the page");
        stage.window = own;
    }
    let adjustment = panel.scroll_position();
    let end = |a: &gtk4::Adjustment| a.upper() - a.page_size() - a.value();
    assert!(end(&adjustment) < 5.0, "it opens at its end");
    stage.hold(
        &label_point(&page, "number 29", 0),
        &label_point(&page, "number 29", 6),
    );
    assert!(
        transcript_selection(&page).is_some(),
        "one label selects by itself"
    );
    let (value, upper) = (adjustment.value(), adjustment.upper());
    let sink = stage.view.sink();
    for env in (30..40).flat_map(step) {
        sink(&env);
    }
    assert!(pump_until(&stage.ctx, 5, || adjustment.upper() > upper + 100.0));
    settle(&stage.ctx);
    assert!(
        (adjustment.value() - value).abs() < 1.0,
        "it scrolled under a drag in one text"
    );
    stage.hands.button(1, false);
    assert!(
        pump_until(&stage.ctx, 5, || end(&adjustment) < 5.0),
        "it follows its end after a drag in one text"
    );
    settle(&stage.ctx);

    stage.hold(
        &label_point(&page, "number 38", 0),
        &label_point(&page, "number 39", 6),
    );
    assert!(
        pump_until(&stage.ctx, 5, || !panel.selection().marked().is_empty()),
        "the drag across steps was not seen"
    );
    let read = panel.texts().rows_read();
    for past in 0..6 {
        stage.go(&label_point(&page, "number 39", past));
    }
    assert_eq!(panel.texts().rows_read(), read, "a move reads no row again");
    let (value, upper) = (adjustment.value(), adjustment.upper());
    for env in (40..50).flat_map(step) {
        sink(&env);
    }
    assert!(pump_until(&stage.ctx, 5, || adjustment.upper() > upper + 100.0));
    settle(&stage.ctx);
    assert!(
        (adjustment.value() - value).abs() < 1.0,
        "it scrolled under the pointer"
    );
    stage.hands.button(1, false);
    assert!(
        pump_until(&stage.ctx, 5, || end(&adjustment) < 5.0),
        "it follows its end again"
    );
    stage.close();
    chat.destroy();
}
