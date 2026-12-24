use super::ux_tests::{find_with_class, item_started, shown_view};
use super::*;
use crate::testutil::{descendants, keysym, pump_until, settle, GtkWarningCapture, XKeyboard};
use agent_core::event::{ItemKind, ItemStatus, StreamKind};
use std::time::Duration;

mod edges;

const REPLY: &str = "# Déjà vu\n\nFirst paragraph with `code` in it.\n\n- one\n- two\n\n\
    ```rust\nfn main() {\n    run();\n}\n```\n\n| Name | Size |\n|---|---|\n| 漢字 | 1 |\n\n\
    > A quote 😀\n\nThe last paragraph has [a link](https://example.com/page).";

const DOUBLE_CLICK_MS: u32 = 3_000;

/// A shown conversation with a real pointer and keyboard on it.
struct Stage {
    ctx: glib::MainContext,
    window: gtk4::Window,
    view: ChatView,
    hands: XKeyboard,
}

/// A point of a widget.
type At = (gtk4::Widget, f64, f64);

impl Stage {
    /// Shows `history`, or returns nothing where no pointer can be moved.
    fn new(width: i32, history: &[Envelope]) -> Option<Self> {
        let ctx = crate::testutil::native_init();
        let (window, view) = shown_view(width, history, &ctx);
        window.set_default_size(width, 1000);
        settle(&ctx);
        match XKeyboard::open(&window) {
            Ok(hands) => {
                hands.focus();
                assert!(
                    pump_until(&ctx, 10, || window.is_active()),
                    "the window has the keyboard focus"
                );
                settle(&ctx);
                Some(Self {
                    ctx,
                    window,
                    view,
                    hands,
                })
            }
            Err(why) => {
                assert!(
                    !crate::testutil::real_keys_required(),
                    "no pointer on this display: {why}"
                );
                eprintln!("SKIPPED the pointer: {why}");
                window.destroy();
                None
            }
        }
    }

    fn inner(&self) -> Rc<Inner> {
        self.view.inner().expect("view")
    }

    fn root(&self) -> gtk4::Widget {
        self.inner().transcript.widget().clone().upcast()
    }

    fn selection(&self) -> Rc<selection::Selection> {
        self.inner().transcript.selection().clone()
    }

    fn text(&self) -> Option<String> {
        self.selection().text(usize::MAX)
    }

    /// Returns the point just before `needle` in the label that shows it.
    fn before(&self, needle: &str) -> At {
        label_point(&self.root(), needle, 0)
    }

    /// Returns the point just after `needle` in the label that shows it.
    fn after(&self, needle: &str) -> At {
        label_point(&self.root(), needle, needle.len())
    }

    fn go(&self, at: &At) {
        self.hands.point(&at.0, at.1, at.2);
        settle(&self.ctx);
    }

    /// Presses at one point, moves to another and stays there.
    fn hold(&self, from: &At, to: &At) {
        self.go(from);
        self.hands.button(1, true);
        settle(&self.ctx);
        let to_root =
            to.0.compute_point(
                &self.window,
                &gtk4::graphene::Point::new(to.1 as f32, to.2 as f32),
            )
            .expect("in the window");
        let from_root = from
            .0
            .compute_point(
                &self.window,
                &gtk4::graphene::Point::new(from.1 as f32, from.2 as f32),
            )
            .expect("in the window");
        for step in 1..=4 {
            let part = |a: f32, b: f32| f64::from(a + (b - a) * step as f32 / 4.0);
            self.hands.point(
                &self.window,
                part(from_root.x(), to_root.x()),
                part(from_root.y(), to_root.y()),
            );
            settle(&self.ctx);
        }
    }

    fn drag(&self, from: &At, to: &At) {
        self.hold(from, to);
        self.hands.button(1, false);
        settle(&self.ctx);
    }

    fn click(&self, at: &At) {
        self.go(at);
        self.hands.button(1, true);
        self.hands.button(1, false);
        settle(&self.ctx);
    }

    /// Double-clicks where the pointer is.
    fn press_twice(&self) {
        self.press_times(2);
    }

    /// Clicks `times` times where the pointer is, as one multiple click the next one is not part of.
    fn press_times(&self, times: usize) {
        let settings = gtk4::Settings::default().expect("settings");
        let before = settings.gtk_double_click_time();
        settings.set_gtk_double_click_time(DOUBLE_CLICK_MS as i32);
        for _ in 0..times {
            self.hands.button(1, true);
            self.hands.button(1, false);
            settle(&self.ctx);
        }
        settings.set_gtk_double_click_time(before);
        self.ctx
            .block_on(glib::timeout_future(Duration::from_millis(
                DOUBLE_CLICK_MS.into(),
            )));
    }

    fn control(&self, key: char) {
        self.hands.key(keysym::CONTROL_L, true);
        self.hands.tap(u64::from(u32::from(key)), false);
        self.hands.key(keysym::CONTROL_L, false);
        settle(&self.ctx);
    }

    fn clipboard(&self) -> String {
        self.ctx
            .block_on(self.window.clipboard().read_text_future())
            .expect("a readable clipboard")
            .map(String::from)
            .unwrap_or_default()
    }

    fn close(self) {
        self.window.destroy();
        while self.ctx.pending() {
            self.ctx.iteration(false);
        }
    }
}

/// Returns the point at byte `past` of `needle` in the label under `root` that shows it.
fn label_point(root: &gtk4::Widget, needle: &str, past: usize) -> At {
    let label = descendants(root)
        .into_iter()
        .filter(|w| w.is_mapped())
        .filter_map(|w| w.downcast::<gtk4::Label>().ok())
        .find(|l| l.text().contains(needle))
        .unwrap_or_else(|| panic!("no label shows {needle:?}"));
    let at = label.text().find(needle).expect("found") + past;
    let spot = label.layout().index_to_pos(at as i32);
    let (x, y) = label.layout_offsets();
    let scale = f64::from(gtk4::pango::SCALE);
    (
        label.upcast(),
        f64::from(x) + f64::from(spot.x()) / scale,
        f64::from(y) + f64::from(spot.y() + spot.height() / 2) / scale,
    )
}

fn user(id: &str, text: &str) -> [Envelope; 2] {
    [
        Envelope::item_started(id, ItemKind::UserMessage, "", None, None),
        Envelope::snapshot(id, StreamKind::Assistant, text),
    ]
}

fn reply(id: &str, text: &str) -> [Envelope; 2] {
    [
        Envelope::item_started(id, ItemKind::AssistantMessage, "", None, None),
        Envelope::snapshot(id, StreamKind::Assistant, text),
    ]
}

fn command(id: &str, line: &str, output: &str) -> [Envelope; 2] {
    [
        item_started(
            id,
            ItemKind::Command,
            "Bash",
            serde_json::json!({ "command": line }),
        ),
        Envelope::item_completed(id, ItemStatus::Completed, Some(output), None),
    ]
}

fn conversation() -> Vec<Envelope> {
    let mut history = Vec::new();
    history.extend(user("u1", "What did we see here?"));
    history.extend(command("c1", "make lint", "hidden output"));
    history.extend(reply("a1", REPLY));
    history.extend(user("u2", "Thanks for that"));
    history
}

/// Checks that one drag selects and copies every text between its ends, both ways.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_drag_selects_across_messages() {
    let Some(stage) = Stage::new(900, &conversation()) else {
        return;
    };
    let warnings = GtkWarningCapture::start();
    let (from, to) = (stage.before("did we see"), stage.after("The last"));
    stage.drag(&from, &to);
    let text = stage.text().expect("a selection");
    crate::testutil::capture_window(&stage.window, "transcript-selection");
    assert!(text.starts_with("did we see here?\n\n"), "{text:?}");
    assert!(text.contains("make lint"), "{text:?}");
    assert!(!text.contains("hidden output"), "{text:?}");
    assert!(
        text.ends_with(
            "Déjà vu\n\nFirst paragraph with code in it.\n\n• one\n• two\n\n\
             fn main() {\n    run();\n}\n\nName\tSize\n漢字\t1\n\nA quote 😀\n\nThe last"
        ),
        "{text:?}"
    );
    assert!(stage.selection().marked().len() > 10);

    stage.control('c');
    assert_eq!(stage.clipboard(), text);
    assert_eq!(
        stage.inner().transcript.selected_text(usize::MAX),
        Some(text.clone())
    );

    stage.hands.tap(keysym::ESCAPE, false);
    settle(&stage.ctx);
    assert_eq!(stage.text(), None);
    assert!(stage.selection().marked().is_empty());

    stage.drag(&to, &from);
    assert_eq!(stage.text().as_deref(), Some(text.as_str()), "upwards");

    stage.click(&stage.before("Thanks"));
    assert_eq!(stage.text(), None, "a click clears it");

    let view = descendants(&stage.root())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::TextView>().ok())
        .find(|v| {
            let (start, end) = v.buffer().bounds();
            v.buffer().text(&start, &end, true).contains("fn main")
        })
        .expect("the code block");
    let mut iter = view.buffer().iter_at_line(1).expect("line 1");
    iter.forward_chars(7);
    let spot = view.iter_location(&iter);
    let (x, y) = view.buffer_to_window_coords(
        gtk4::TextWindowType::Widget,
        spot.x(),
        spot.y() + spot.height() / 2,
    );
    let in_code: At = (view.clone().upcast(), f64::from(x), f64::from(y));
    stage.drag(&stage.before("code"), &in_code);
    assert_eq!(
        stage.text().as_deref(),
        Some("code in it.\n\n• one\n• two\n\nfn main() {\n    run")
    );

    let paragraph = stage.before("First paragraph");
    let blank: At = (paragraph.0.clone(), -12.0, paragraph.2);
    stage.drag(&blank, &stage.after("• one"));
    assert_eq!(
        stage.text().as_deref(),
        Some("First paragraph with code in it.\n\n• one"),
        "from the blank margin"
    );
    stage.hands.key(keysym::SHIFT_L, true);
    stage.click(&stage.after("A quote"));
    stage.hands.key(keysym::SHIFT_L, false);
    let text = stage.text().expect("extended");
    assert!(
        text.starts_with("First paragraph") && text.ends_with("漢字\t1\n\nA quote"),
        "{text:?}"
    );

    use crate::config::{ThemeChoice, ThemePair};
    for (choice, name) in [
        (ThemeChoice::AgentTerminalLight, "light"),
        (ThemeChoice::System, "system"),
        (ThemeChoice::AgentTerminal, "dark"),
    ] {
        crate::palette::apply(choice, ThemePair::default());
        settle(&stage.ctx);
        crate::testutil::capture_window(&stage.window, &format!("transcript-selection-{name}"));
        assert_eq!(stage.text().as_deref(), Some(text.as_str()), "{choice}");
    }
    stage.control('a');
    let text = stage.text().expect("everything");
    assert!(
        text.contains("What did we see here?") && text.ends_with("Thanks for that"),
        "{text:?}"
    );

    let quote = stage.before("quote");
    stage.go(&quote);
    stage.press_twice();
    assert_eq!(stage.text(), None, "a text's own word");
    let name = descendants(&stage.root())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::Label>().ok())
        .find(|l| l.is_mapped() && l.text() == "Claude")
        .expect("the agent's name");
    stage.go(&(name.clone().upcast(), 5.0, f64::from(name.height()) / 2.0));
    stage.press_twice();
    assert_eq!(stage.text().as_deref(), Some("Claude"), "a name's word");

    stage.hands.button(3, true);
    stage.hands.button(3, false);
    settle(&stage.ctx);
    let copy = descendants(&stage.root())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::Button>().ok())
        .find(|b| b.is_mapped() && b.label().as_deref() == Some("Copy"))
        .expect("the menu's Copy");
    copy.emit_clicked();
    settle(&stage.ctx);
    assert_eq!(stage.clipboard(), "Claude");
    let warnings = warnings.take();
    assert!(warnings.is_empty(), "{warnings:#?}");
    stage.close();
}

/// Checks that links, card headers and selections inside one text still work.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_clicks_still_act_and_drags_do_not() {
    let Some(stage) = Stage::new(900, &conversation()) else {
        return;
    };
    let link = stage.after("a li");
    let followed = Rc::new(Cell::new(0));
    link.0
        .downcast_ref::<gtk4::Label>()
        .expect("a label")
        .connect_activate_link({
            let followed = followed.clone();
            move |_, _| {
                followed.set(followed.get() + 1);
                glib::Propagation::Stop
            }
        });
    stage.click(&link);
    assert_eq!(followed.get(), 1, "the link was not followed");

    let title: gtk4::Label = find_with_class(&stage.root(), "card-title");
    let card = title
        .ancestor(gtk4::Button::static_type())
        .and_then(|header| header.parent())
        .expect("the card");
    let open = || {
        card.last_child()
            .and_downcast::<gtk4::Revealer>()
            .expect("the card's body")
            .reveals_child()
    };
    let on_title: At = (title.clone().upcast(), 3.0, f64::from(title.height()) / 2.0);
    let was = open();
    stage.click(&on_title);
    assert_ne!(open(), was, "a click toggles the card");
    let was = open();
    stage.drag(&on_title, &stage.after("First para"));
    assert_eq!(open(), was, "a drag does not");
    let text = stage.text().expect("from the title");
    assert!(text.contains(title.text().as_str()), "{text:?}");
    assert!(
        text.contains("hidden output") && text.ends_with("First para"),
        "an open card's output is selected: {text:?}"
    );

    stage.drag(
        &stage.before("paragraph with"),
        &stage.after("paragraph wi"),
    );
    assert_eq!(stage.text(), None, "one label selects by itself");
    let native = || transcript_selection(&stage.root());
    assert_eq!(native().as_deref(), Some("paragraph wi"));

    stage.go(&stage.after("The la"));
    stage.press_twice();
    assert_eq!(native().as_deref(), Some("last"), "a double click");
    stage.close();
}

/// Checks that dragging past an edge scrolls the view and selects on.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_drag_past_the_edge_scrolls_and_selects() {
    let history: Vec<Envelope> = (0..400)
        .flat_map(|n| reply(&format!("m{n}"), &format!("Message number {n} of many")))
        .collect();
    let Some(stage) = Stage::new(900, &history) else {
        return;
    };
    let (_, adjustment) = stage.inner().transcript.scroll_parts();
    let start = adjustment.value();
    let from = stage.after("Message number 399");
    let above: At = (stage.root(), from.1, -30.0);
    stage.hold(&from, &above);
    assert!(
        pump_until(&stage.ctx, 20, || stage.text().is_some_and(|t| t
            .lines()
            .filter(|l| !l.is_empty())
            .count()
            > 60)),
        "the selection stopped growing at {:?}",
        stage.text().map(|t| t.len())
    );
    assert!(adjustment.value() < start - 500.0);
    stage.hands.button(1, false);
    settle(&stage.ctx);
    let text = stage.text().expect("a selection");
    assert!(text.ends_with("Message number 399"), "{text:?}");
    let settled = adjustment.value();
    assert!(
        !pump_until(&stage.ctx, 1, || (adjustment.value() - settled).abs() > 1.0),
        "it scrolled on after the release"
    );

    stage.control('a');
    stage.control('c');
    assert!(pump_until(&stage.ctx, 20, || {
        let text = stage.clipboard();
        text.starts_with("Claude\nMessage number 0 of many\n\nClaude\nMessage number 1 of many")
            && text.ends_with("Message number 399 of many")
    }));
    let started = std::time::Instant::now();
    let picked = stage.inner().transcript.selected_text(100).expect("some");
    assert!(picked.len() < 400, "it read on: {}", picked.len());
    assert!(started.elapsed().as_secs() < 2);
    stage.close();
}

/// Checks that a selection outlives changes elsewhere and goes when its own text changes.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_selection_survives_what_does_not_change_it() {
    let Some(stage) = Stage::new(900, &conversation()) else {
        return;
    };
    let sink = stage.view.sink();
    let send = |env: Envelope| {
        sink(&env);
        settle(&stage.ctx);
    };
    let (from, to) = (stage.before("did we see"), stage.after("First para"));
    stage.drag(&from, &to);
    let text = stage.text().expect("a selection");
    for env in reply("a9", "Something new arrives") {
        send(env);
    }
    send(Envelope::delta("a9", StreamKind::Assistant, " and goes on"));
    assert_eq!(stage.text().as_deref(), Some(text.as_str()));
    assert!(!stage.selection().marked().is_empty());

    let title: gtk4::Label = find_with_class(&stage.root(), "card-title");
    let header = title
        .ancestor(gtk4::Button::static_type())
        .and_downcast::<gtk4::Button>()
        .expect("the card's header");
    header.emit_clicked();
    settle(&stage.ctx);
    let opened = stage.text().expect("kept when a card opens");
    assert!(opened.contains("hidden output"), "{opened:?}");
    header.emit_clicked();
    settle(&stage.ctx);
    assert_eq!(stage.text().as_deref(), Some(text.as_str()));

    let inner = stage.inner();
    inner.transcript.reset(&inner.model.borrow());
    settle(&stage.ctx);
    assert_eq!(
        stage.text().as_deref(),
        Some(text.as_str()),
        "kept when the rows are built again"
    );

    send(Envelope::snapshot("u1", StreamKind::Assistant, "Rewritten"));
    assert_eq!(stage.text(), None, "dropped with its text");
    assert!(stage.selection().marked().is_empty());
    stage.close();
}

/// Checks that a sub-agent's own page selects across its steps too.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_the_sub_agent_page_selects_across_steps() {
    let mut history = vec![item_started(
        "agent",
        ItemKind::Subagent,
        "Explore",
        serde_json::json!({"description": "Find it", "prompt": "Look for the writers"}),
    )];
    for (id, text) in [("s1", "The first step"), ("s2", "The second step")] {
        history.push(Envelope::item_started(
            id,
            ItemKind::AssistantMessage,
            "",
            None,
            Some("agent"),
        ));
        history.push(Envelope::snapshot(id, StreamKind::Assistant, text));
    }
    let Some(mut stage) = Stage::new(900, &history) else {
        return;
    };
    stage.inner().open_subagent("agent");
    settle(&stage.ctx);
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
    let from = label_point(&page, "the writers", 0);
    let to = label_point(&page, "The second", "The second".len());
    stage.drag(&from, &to);
    assert_eq!(
        panel.selection().text(usize::MAX).as_deref(),
        Some("the writers\n\nClaude\nThe first step\n\nClaude\nThe second")
    );
    stage.control('c');
    assert_eq!(
        stage.clipboard(),
        "the writers\n\nClaude\nThe first step\n\nClaude\nThe second"
    );
    stage.close();
    chat.destroy();
}
