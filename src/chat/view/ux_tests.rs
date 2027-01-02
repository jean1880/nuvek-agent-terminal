use super::tests::StubBackend;
use super::*;
use crate::testutil::settle;
use agent_core::event::{
    Decision, ItemKind, PlanStep, Question, QuestionOption, ResponseCapability, StepStatus,
    StreamKind,
};

/// Checks that lifecycle hints survive the narrow breakpoints.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_header_lifecycle_hints_survive_narrow_breakpoints() {
    let ctx = crate::testutil::native_init();
    for width in [360, 650, 950, 1100] {
        let header = header::Header::new();
        header.set_agent(
            Driver::Local,
            Some("Ollama (RTX 4080)"),
            Some("qwen2.5-coder:14b"),
            None,
            None,
        );
        let window = gtk4::Window::new();
        window.set_default_size(width, 100);
        window.set_child(Some(&header.bin));
        window.present();
        let activity = model::Activity::Starting;
        header.set_activity(&activity);
        crate::testutil::settle(&ctx);
        assert!(
            header.activity_words_shown(),
            "{activity:?} hidden at {width}px"
        );
        assert_eq!(header.activity_shown(), activity.text());
        let (edge, available) = header.right_edge();
        assert!(
            edge <= available + 1.0,
            "{activity:?} clipped at {width}px: {edge} > {available}"
        );
        assert!(
            window.width() <= width,
            "{activity:?} expanded the window at {width}px"
        );
        header.set_activity(&model::Activity::WaitingForWorkers {
            names: vec!["worker".into()],
        });
        crate::testutil::settle(&ctx);
        assert_eq!(header.activity_words_shown(), width > 976);
        window.destroy();
        while ctx.pending() {
            ctx.iteration(false);
        }
    }
}

/// Checks that the agent chip keeps its single-line pill shape.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_header_agent_chip_stays_pill_shaped() {
    let ctx = crate::testutil::native_init();
    let (window, view) = shown_view(1100, &[], &ctx);
    let inner = view.inner().expect("view");

    let pill_bounds = |w: i32| {
        window.set_default_size(w, 760);
        crate::testutil::settle(&ctx);
        let overflow = crate::testutil::overflowing_bins(view.upcast_ref());
        assert!(overflow.is_empty(), "overflow at {w}px: {overflow:?}");
        inner
            .header
            .chip
            .compute_bounds(&inner.header.bin)
            .expect("mapped chip bounds")
    };

    let base_wide = pill_bounds(1100);
    let base_h = base_wide.height();
    let steady_bin_h = inner.header.bin.height();
    assert!(
        base_wide.width() > base_h * 2.0,
        "wide chip should be pill-shaped, got {base_wide:?}"
    );

    let base_compact = pill_bounds(420);
    let compact_bin_h = inner.header.bin.height();
    assert!(
        (base_compact.height() - base_h).abs() <= 1.0,
        "compact chip stretched vertically: {} vs {base_h}",
        base_compact.height()
    );
    assert!(
        base_compact.width() > base_compact.height() * 1.5,
        "compact chip lost its pill aspect ratio: {base_compact:?}"
    );

    inner.header.set_pending_mode(Some(Mode::Bypass));
    let pending_compact = pill_bounds(420);
    assert!(
        (pending_compact.height() - base_h).abs() <= 1.0,
        "pending mode ballooned chip height: {} vs {base_h} ({pending_compact:?})",
        pending_compact.height()
    );
    inner.header.set_pending_mode(None);
    let recovered_compact = pill_bounds(420);
    assert!(
        (recovered_compact.height() - base_h).abs() <= 1.0,
        "cleared pending mode left chip stretched: {}",
        recovered_compact.height()
    );
    assert_eq!(
        inner.header.bin.height(),
        compact_bin_h,
        "header strip failed to release deferred-mode height"
    );

    view.set_text_scale(1.6);
    let scaled = pill_bounds(1100);
    assert!(scaled.height() > base_h);
    view.set_text_scale(1.0);
    let reset_wide = pill_bounds(1100);
    assert!(
        (reset_wide.height() - base_h).abs() <= 1.0,
        "zoom reset left chip stretched: {} vs {base_h}",
        reset_wide.height()
    );
    assert_eq!(
        inner.header.bin.height(),
        steady_bin_h,
        "zoom reset left header strip bloated"
    );

    inner.header.set_agent(
        Driver::Local,
        Some("Ollama\nRTX 4080"),
        Some("qwen2.5-coder\n14b"),
        None,
        None,
    );
    let multiline = pill_bounds(1100);
    assert!(
        (multiline.height() - base_h).abs() <= 1.0,
        "multiline label grew chip height: {} vs {base_h}",
        multiline.height()
    );

    window.destroy();
    while ctx.pending() {
        ctx.iteration(false);
    }
}

/// When a header's width changes, next to a change of its text scale.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Resized {
    WithTheScale,
    FramesLater,
    WhileHidden,
}

/// Checks that the header asks for exactly its height after each change, on a loop never idle.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_the_header_is_fitted_while_the_main_loop_is_busy() {
    use adw::prelude::BreakpointBinExt;
    use Resized::{FramesLater, WhileHidden, WithTheScale};
    let ctx = crate::testutil::native_init();
    for (from, to, resized) in [
        ((977, 1.0), (720, 3.0), WithTheScale),
        ((600, 1.0), (600, 2.0), WithTheScale),
        ((600, 2.0), (600, 1.0), WithTheScale),
        ((360, 1.0), (360, 2.0), WithTheScale),
        ((360, 2.0), (360, 1.0), WithTheScale),
        ((1200, 1.0), (600, 1.5), FramesLater),
        ((1200, 1.0), (600, 2.0), FramesLater),
        ((360, 2.0), (1200, 1.0), FramesLater),
        ((1200, 1.0), (600, 2.0), WhileHidden),
        ((360, 1.0), (360, 2.0), WhileHidden),
        ((360, 2.0), (360, 1.0), WhileHidden),
    ] {
        let at = format!("{from:?} to {to:?}, {resized:?}");
        let (window, view) = shown_view(from.0, &[], &ctx);
        window.set_child(gtk4::Widget::NONE);
        let pages = gtk4::Stack::new();
        pages.set_hhomogeneous(false);
        pages.add_named(&view, Some("thread"));
        pages.add_named(&gtk4::Label::new(Some("Other")), Some("other"));
        window.set_child(Some(&pages));
        let inner = view.inner().expect("view");
        let header = &inner.header;
        view.apply(&Envelope::new(Event::TurnStarted { model: None }));
        view.apply(&Envelope::new(Event::ModeChanged {
            mode: Mode::AcceptEdits,
        }));
        let font = || {
            let font = header.mode.pango_context().font_description();
            f64::from(font.expect("the picker's font").size())
        };
        let unscaled = font();
        let drawn_at = |scale: f64| (font() / unscaled - scale).abs() < 0.01;
        view.set_text_scale(from.1);
        assert!(
            crate::testutil::pump_until(&ctx, 20, || {
                header.bin.width() == from.0 && drawn_at(from.1)
            }),
            "{at}: starts {} wide, font {} of {unscaled}",
            header.bin.width(),
            font()
        );
        settle(&ctx);
        let drawn = Rc::new(Cell::new(0));
        window.add_tick_callback({
            let drawn = drawn.clone();
            move |_, _| {
                drawn.set(drawn.get() + 1);
                glib::ControlFlow::Continue
            }
        });
        let frames = |n: u32| {
            let end = drawn.get() + n;
            assert!(
                crate::testutil::pump_until(&ctx, 20, || drawn.get() >= end),
                "{at}: no frames"
            );
        };
        let busy =
            glib::idle_add_local_full(glib::Priority::from(150), || glib::ControlFlow::Continue);
        let before = header.bin.current_breakpoint();
        if resized == WhileHidden {
            pages.set_visible_child_name("other");
            frames(5);
            assert!(!header.bin.is_mapped(), "{at}: still shown");
        }
        view.set_text_scale(to.1);
        if resized == FramesLater {
            frames(12);
        }
        window.set_default_size(to.0, 760);
        if resized == WhileHidden {
            frames(12);
            pages.set_visible_child_name("thread");
        }
        assert!(
            crate::testutil::pump_until(&ctx, 20, || {
                header.bin.is_mapped()
                    && header.bin.width() == to.0
                    && drawn_at(to.1)
                    && (from.0 == 360 && to.0 == 360 || header.bin.current_breakpoint() != before)
            }),
            "{at}: {} wide, font {} of {unscaled}, mode picker {} high",
            header.bin.width(),
            font(),
            header.mode.height()
        );
        frames(12);
        let strip = header.bin.child().expect("the strip");
        assert_eq!(
            header.bin.height_request(),
            crate::testutil::min_size(&strip, gtk4::Orientation::Vertical),
            "{at}: the height asked for, and the strip's"
        );
        busy.remove();
        view.set_text_scale(1.0);
        window.destroy();
    }
}

#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_ux_matrix() {
    let ctx = crate::testutil::native_init();
    for (width, scale, pane_open) in [
        (360, 1.0, false),
        (560, 1.0, true),
        (950, 1.0, true),
        (360, 2.0, false),
        (560, 2.0, false),
        (950, 2.0, true),
    ] {
        let view = ChatView::new(StubBackend::new(Driver::Codex));
        view.set_text_scale(scale);
        let mut history = demo::DemoBackend::stress_history(220);
        for (id, kind, text) in [
            (
                "command",
                ItemKind::Command,
                format!("git show {}", "a".repeat(900)),
            ),
            (
                "search",
                ItemKind::WebSearch,
                format!("https://example.invalid/{}", "b".repeat(900)),
            ),
            (
                "file",
                ItemKind::FileRead,
                format!("src/{}.rs", "c".repeat(900)),
            ),
        ] {
            history.push(Envelope::item_started(
                id,
                kind,
                text.clone(),
                Some(serde_json::json!({"command": text, "file_path": text})),
                None,
            ));
        }
        history.extend([
            Envelope::new(Event::ModelChanged {
                model: "first-model".into(),
            }),
            Envelope::new(Event::ModelChanged {
                model: "m".repeat(900),
            }),
            Envelope::new(Event::TurnStarted { model: None }),
            Envelope::new(Event::PlanUpdated {
                steps: vec![
                    PlanStep {
                        text: "p".repeat(300),
                        status: StepStatus::InProgress,
                    },
                    PlanStep {
                        text: "Second step".into(),
                        status: StepStatus::Pending,
                    },
                ],
            }),
            Envelope::new(Event::QuestionRequested {
                source: Default::default(),
                questions: vec![Question {
                    id: "q1".into(),
                    header: "h".repeat(300),
                    question: format!("Pick one {}", "q".repeat(300)),
                    options: vec![
                        QuestionOption {
                            label: "o".repeat(300),
                            description: Some("d".repeat(300)),
                            preview: None,
                        },
                        QuestionOption {
                            label: "Short".into(),
                            description: None,
                            preview: None,
                        },
                    ],
                    multi_select: false,
                }],
            })
            .request("wide-question"),
        ]);
        history.push(Envelope::item_started(
            "markdown",
            ItemKind::AssistantMessage,
            "",
            None,
            None,
        ));
        history.push(Envelope::snapshot(
            "markdown",
            StreamKind::Assistant,
            format!(
                "A link: https://example.invalid/{}\n\n```rust\n{}\n```",
                "d".repeat(900),
                "e".repeat(900)
            ),
        ));
        history.push(Envelope::item_started(
            "user",
            ItemKind::UserMessage,
            "",
            None,
            None,
        ));
        history.push(Envelope::snapshot(
            "user",
            StreamKind::Assistant,
            format!("Visible message {}", "f".repeat(900)),
        ));
        view.replay(&history);
        let side = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        side.set_size_request(140, -1);
        side.set_visible(pane_open);
        let pane = gtk4::Paned::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .start_child(&view)
            .end_child(&side)
            .shrink_start_child(true)
            .shrink_end_child(true)
            .build();
        pane.set_position(width - 140);
        let window = gtk4::Window::new();
        window.set_default_size(width, 560);
        window.set_child(Some(&pane));
        window.present();
        let inner = view.inner().expect("view");
        let settled = crate::testutil::pump_until(&ctx, 8, || {
            inner.transcript.frames() >= 3
                && inner
                    .transcript
                    .last_row_overflow()
                    .is_some_and(|(over, following)| following && over <= 2.0)
        });
        crate::testutil::capture_window(
            &window,
            &format!(
                "matrix-{width}-scale-{}-pane-{pane_open}",
                (scale * 100.0) as u32
            ),
        );
        assert!(
            settled,
            "following failed at {width}px scale {scale}: {}",
            inner.transcript.scroll_debug()
        );
        assert!(
            window.width() <= width,
            "requested {width}px scale {scale}, window expanded to {}px: {}",
            window.width(),
            crate::testutil::min_size_report(
                view.upcast_ref(),
                gtk4::Orientation::Horizontal,
                width
            )
        );
        for id in ["command", "search", "file", "markdown", "user"] {
            let (bounds, viewport_width) = inner
                .transcript
                .row_bounds_in_viewport(id)
                .expect("mapped row in viewport");
            assert!(
                bounds.x() >= 0.0 && bounds.x() + bounds.width() <= viewport_width as f32 + 1.0,
                "{id} clipped at {width}px scale {scale}, viewport {viewport_width}px: {bounds:?}\n{}",
                crate::testutil::min_size_report(
                    view.upcast_ref(),
                    gtk4::Orientation::Horizontal,
                    width
                )
            );
        }
        inner
            .header
            .set_activity(&model::Activity::WaitingForWorkers {
                names: vec!["a-very-long-worker-name".into(); 3],
            });
        crate::testutil::settle(&ctx);
        let (edge, available) = inner.header.right_edge();
        if width == 360 {
            assert!(
                !inner.header.activity_words_shown(),
                "the compact header keeps the spinner and drops the words (scale {scale})"
            );
        } else if width == 950 && scale == 1.0 {
            assert!(
                !inner.header.activity_words_shown(),
                "below the usage meter's width the words go first, the meter stays"
            );
        }
        assert!(
            edge <= available + 1.0,
            "header clipped at {width}px scale {scale}: last item ends at {edge}, strip is {available}"
        );
        let overflow = crate::testutil::overflowing_bins(view.upcast_ref());
        assert!(
            overflow.is_empty(),
            "overflow at {width}px scale {scale}: {overflow:?}"
        );
        window.destroy();
        while ctx.pending() {
            ctx.iteration(false);
        }
    }
}

/// A window of `width` px holding a demo-backed view that has replayed `history`.
pub(super) fn shown_view(
    width: i32,
    history: &[Envelope],
    ctx: &glib::MainContext,
) -> (gtk4::Window, ChatView) {
    for driver in [Driver::Claude, Driver::Codex] {
        crate::availability::AgentAvailability::shared().set(
            driver,
            crate::availability::Availability::Ready("/usr/bin/agent".into()),
        );
    }
    let backend = demo::demo_backend();
    let view = ChatView::new(backend.clone());
    backend.connect(view.sink());
    view.set_account_status(demo::demo_account_status());
    view.set_model_source(Rc::new(demo::DemoModels));
    view.replay(history);
    let window = gtk4::Window::new();
    window.set_default_size(width, 760);
    window.set_child(Some(&view));
    window.present();
    settle(ctx);
    (window, view)
}

/// Returns what a press at the centre of a widget hits when it misses its target.
fn press_reaches(
    window: &gtk4::Window,
    w: &impl IsA<gtk4::Widget>,
    target: &impl IsA<gtk4::Widget>,
) -> Result<(), String> {
    let w = w.upcast_ref::<gtk4::Widget>();
    let bounds = w
        .compute_bounds(window)
        .ok_or_else(|| format!("{} has no bounds", w.type_().name()))?;
    if bounds.width() < 1.0 || bounds.height() < 1.0 {
        return Err(format!("{} is not laid out", w.type_().name()));
    }
    let (x, y) = (
        f64::from(bounds.x() + bounds.width() / 2.0),
        f64::from(bounds.y() + bounds.height() / 2.0),
    );
    let picked = window
        .pick(x, y, gtk4::PickFlags::DEFAULT)
        .ok_or("nothing under the press")?;
    if picked
        .downcast_ref::<gtk4::Label>()
        .is_some_and(|l| l.is_selectable())
    {
        return Err(format!(
            "a selectable label {:?} claims the press",
            picked.downcast_ref::<gtk4::Label>().map(|l| l.text())
        ));
    }
    let target = target.upcast_ref::<gtk4::Widget>();
    let mut at = Some(picked.clone());
    while let Some(widget) = at {
        if &widget == target {
            return Ok(());
        }
        at = widget.parent();
    }
    Err(format!(
        "the press landed on {} ({}), outside {}",
        picked.type_().name(),
        picked.css_classes().join("."),
        target.type_().name()
    ))
}

/// The first widget under `root` of type `T` with CSS class `class`.
pub(super) fn find_with_class<T: IsA<gtk4::Widget>>(
    root: &impl IsA<gtk4::Widget>,
    class: &str,
) -> T {
    crate::testutil::descendants(root.upcast_ref())
        .into_iter()
        .filter(|w| w.has_css_class(class) && w.is_mapped())
        .find_map(|w| w.downcast::<T>().ok())
        .unwrap_or_else(|| panic!("no {} with class {class}", std::any::type_name::<T>()))
}

fn ancestor<T: IsA<gtk4::Widget>>(w: &impl IsA<gtk4::Widget>) -> T {
    let mut at = w.parent();
    while let Some(widget) = at {
        if let Ok(found) = widget.clone().downcast::<T>() {
            return found;
        }
        at = widget.parent();
    }
    panic!("no {} above the widget", std::any::type_name::<T>())
}

pub(super) fn item_started(
    id: &str,
    kind: ItemKind,
    title: &str,
    input: serde_json::Value,
) -> Envelope {
    Envelope::item_started(id, kind, title, Some(input), None)
}

/// Presses every click target of the view and asserts its effect.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_click_matrix() {
    let ctx = crate::testutil::native_init();

    let tools = vec![
        item_started(
            "cmd",
            ItemKind::Command,
            "Bash",
            serde_json::json!({"command": "cargo test --workspace"}),
        ),
        Envelope::item_completed(
            "cmd",
            agent_core::event::ItemStatus::Completed,
            Some("ok"),
            None,
        ),
        Envelope::item_started("think", ItemKind::Reasoning, "", None, None),
        Envelope::snapshot("think", StreamKind::Reasoning, "Weighing the options."),
        Envelope::item_completed(
            "think",
            agent_core::event::ItemStatus::Completed,
            None,
            None,
        ),
    ];
    let mut working = vec![
        Envelope::new(Event::TurnStarted { model: None }),
        Envelope::new(Event::PlanUpdated {
            steps: vec![PlanStep {
                text: "Do the thing".into(),
                status: StepStatus::InProgress,
            }],
        }),
    ];
    working.push(item_started(
        "worker",
        ItemKind::Subagent,
        "Explore",
        serde_json::json!({"description": "Find the writers", "subagent_type": "Explore"}),
    ));
    let asking = vec![Envelope::new(Event::QuestionRequested {
        source: Default::default(),
        questions: vec![Question {
            id: "q1".into(),
            header: "Approach".into(),
            question: "Which one?".into(),
            options: vec![
                QuestionOption {
                    label: "First".into(),
                    description: Some("The quick one".into()),
                    preview: None,
                },
                QuestionOption {
                    label: "Second".into(),
                    description: None,
                    preview: None,
                },
            ],
            multi_select: false,
        }],
    })
    .request("q")];
    let (window, view) = shown_view(1100, &tools, &ctx);
    let revealed = |root: &gtk4::Widget| {
        root.last_child()
            .and_downcast::<gtk4::Revealer>()
            .expect("the card's revealer")
            .reveals_child()
    };

    let title: gtk4::Label = find_with_class(&view, "card-title");
    let header: gtk4::Button = ancestor(&title);
    press_reaches(&window, &title, &header).unwrap_or_else(|e| panic!("tool-card title: {e}"));
    let card = header.parent().expect("card");
    let before = revealed(card.upcast_ref());
    header.emit_clicked();
    settle(&ctx);
    assert_ne!(
        revealed(card.upcast_ref()),
        before,
        "the card did not toggle"
    );

    let thought: gtk4::Label = find_with_class(&view, "reasoning-title");
    let toggle: gtk4::Button = ancestor(&thought);
    press_reaches(&window, &thought, &toggle).unwrap_or_else(|e| panic!("thought: {e}"));
    let root = toggle.parent().expect("reasoning row");
    let before = revealed(root.upcast_ref());
    toggle.emit_clicked();
    settle(&ctx);
    assert_ne!(
        revealed(root.upcast_ref()),
        before,
        "the thought did not toggle"
    );

    window.destroy();

    let (window, view) = shown_view(1100, &working, &ctx);
    let inner = view.inner().expect("view");
    let plan: gtk4::Label = find_with_class(&inner.plan.revealer, "plan-title");
    let plan_toggle: gtk4::Button = ancestor(&plan);
    press_reaches(&window, &plan, &plan_toggle).unwrap_or_else(|e| panic!("plan title: {e}"));
    let body = plan_toggle
        .parent()
        .and_then(|card| card.last_child())
        .and_downcast::<gtk4::Revealer>()
        .expect("plan body");
    let before = body.reveals_child();
    plan_toggle.emit_clicked();
    assert_ne!(body.reveals_child(), before, "the plan did not toggle");

    for class in ["usage-text", "subagent-count"] {
        let text: gtk4::Label = find_with_class(&view, class);
        let menu: gtk4::MenuButton = ancestor(&text);
        press_reaches(&window, &text, &menu).unwrap_or_else(|e| panic!("{class}: {e}"));
        menu.popup();
        settle(&ctx);
        assert!(
            menu.popover().is_some_and(|p| p.is_visible()),
            "{class} did not open its popover"
        );
        menu.popdown();
        settle(&ctx);
    }

    inner.activity_panel.set_expanded(true);
    settle(&ctx);
    let session: gtk4::Box = find_with_class(inner.activity_panel.revealer(), "session-card");
    let name: gtk4::Label = session
        .next_sibling()
        .map(|card| find_with_class(&card, "subagent-name"))
        .expect("a sub-agent's card");
    let card: gtk4::Button = ancestor(&name);
    press_reaches(&window, &name, &card).unwrap_or_else(|e| panic!("agent card: {e}"));
    card.emit_clicked();
    settle(&ctx);
    assert!(
        inner.subagent_panel.borrow().is_some(),
        "the card did not open the sub-agent"
    );
    window.destroy();

    let (window, view) = shown_view(1100, &asking, &ctx);
    let option: gtk4::Label = find_with_class(&view, "option-label");
    let choice: gtk4::ToggleButton = ancestor(&option);
    press_reaches(&window, &option, &choice).unwrap_or_else(|e| panic!("question option: {e}"));
    assert!(!choice.is_active());
    choice.emit_clicked();
    assert!(choice.is_active(), "the option was not chosen");
    window.destroy();

    let approval_state = |inner: &Inner| match &inner
        .model
        .borrow()
        .get("approval:r1")
        .expect("the approval card")
        .body
    {
        model::Body::Approval(a) => a.state,
        other => panic!("not an approval: {other:?}"),
    };
    for pick_deny in [false, true] {
        let history = vec![
            item_started(
                "t1",
                ItemKind::Command,
                "Bash",
                serde_json::json!({"command": "cargo test"}),
            ),
            Envelope::new(Event::ApprovalRequested {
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
        ];
        let (window, view) = shown_view(1100, &history, &ctx);
        let inner = view.inner().expect("view");
        assert_eq!(approval_state(&inner), model::ApprovalState::Pending);
        let button = if pick_deny {
            inner.interruption.deny_btn.clone()
        } else {
            inner.interruption.allow_btn.clone()
        };
        press_reaches(&window, &button, &button)
            .unwrap_or_else(|e| panic!("shelf approval button: {e}"));
        button.emit_clicked();
        settle(&ctx);
        let expected = if pick_deny {
            Decision::Deny
        } else {
            Decision::Allow
        };
        assert!(
            matches!(
                approval_state(&inner),
                model::ApprovalState::Sent(d) | model::ApprovalState::Resolved(d) if d == expected
            ),
            "the shelf button did not answer the approval: {:?}",
            approval_state(&inner)
        );
        window.destroy();
    }

    let slots = |tool: &str, options: Vec<Decision>| {
        let input = if tool == super::permission::TOOL {
            serde_json::json!({
                "cwd": "/w", "reason": null, "renderable": true,
                "entries": [{"access": "write", "target": {"kind": "path", "path": "/w/out"}}],
                "network": null, "session_allowed": true, "warning": null, "requested": {}
            })
        } else {
            serde_json::json!({"command": "cargo test"})
        };
        let history = vec![Envelope::new(Event::ApprovalRequested {
            tool: tool.into(),
            title: None,
            input,
            reason: None,
            options,
            response: ResponseCapability::Live,
            remembers: None,
        })
        .request("r1")];
        let (window, view) = shown_view(1100, &history, &ctx);
        let inner = view.inner().expect("view");
        let at = |button: &gtk4::Widget| {
            let slot = button.parent().expect("the button's slot");
            let b = slot.compute_bounds(&window).expect("the slot is laid out");
            (b.x(), b.y(), b.width(), b.height())
        };
        let placed = (
            at(inner.interruption.deny_btn.upcast_ref()),
            at(inner.interruption.allow_btn.upcast_ref()),
        );
        window.destroy();
        placed
    };
    let plain = slots("Bash", vec![Decision::Allow, Decision::Deny]);
    for (case, options, tool) in [
        (
            "with the grants menu",
            vec![
                Decision::Allow,
                Decision::AllowForSession,
                Decision::AllowAlways,
                Decision::Deny,
            ],
            "Bash",
        ),
        (
            "with Cancel for Deny",
            vec![Decision::Allow, Decision::Cancel],
            "Bash",
        ),
        (
            "for a permission request",
            vec![Decision::Allow, Decision::AllowForSession, Decision::Deny],
            super::permission::TOOL,
        ),
    ] {
        assert_eq!(
            slots(tool, options),
            plain,
            "the shelf buttons moved {case}"
        );
    }

    let (window, view) = shown_view(1100, &asking, &ctx);
    let inner = view.inner().expect("view");
    let option: gtk4::Label = find_with_class(&view, "option-label");
    ancestor::<gtk4::ToggleButton>(&option).emit_clicked();
    let submit = crate::testutil::descendants(view.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::Button>().ok())
        .find(|b| b.label().as_deref() == Some("Send answers"))
        .expect("the Send answers button");
    press_reaches(&window, &submit, &submit).unwrap_or_else(|e| panic!("Send answers: {e}"));
    submit.emit_clicked();
    settle(&ctx);
    assert!(
        matches!(
            &inner.model.borrow().get("question:q").expect("question").body,
            model::Body::Question(c) if c.state != model::QuestionState::Pending
        ),
        "Send answers did not send"
    );
    window.destroy();

    let code = vec![
        Envelope::item_started("answer", ItemKind::AssistantMessage, "", None, None),
        Envelope::snapshot(
            "answer",
            StreamKind::Assistant,
            "Here:\n\n```rust\nfn main() {}\n```",
        ),
    ];
    let (window, view) = shown_view(1100, &code, &ctx);
    let inner = view.inner().expect("view");
    let copy: gtk4::Button = find_with_class(&view, "code-copy");
    press_reaches(&window, &copy, &copy).unwrap_or_else(|e| panic!("code Copy: {e}"));
    copy.emit_clicked();
    assert_eq!(
        copy.icon_name().as_deref(),
        Some("at-object-select-symbolic"),
        "Copy did not confirm"
    );
    inner.composer.set_text("hello from the click test");
    let send: gtk4::Button = find_with_class(&view, "send-button");
    press_reaches(&window, &send, &send).unwrap_or_else(|e| panic!("send: {e}"));
    send.emit_clicked();
    settle(&ctx);
    assert!(
        inner
            .model
            .borrow()
            .user_messages()
            .iter()
            .any(|m| m.contains("hello from the click test")),
        "the draft was not sent"
    );
    assert!(
        inner.composer.text().is_empty(),
        "the draft was not cleared"
    );
    window.destroy();

    let entry = gtk4::Entry::new();
    let flow = cards::suggestion_flow(&entry, "Bash", "git log --oneline").expect("flow");
    let holder = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    holder.append(&entry);
    holder.append(&flow);
    let dialog = gtk4::Window::new();
    dialog.set_default_size(700, 300);
    dialog.set_child(Some(&holder));
    dialog.present();
    settle(&ctx);
    let labels: Vec<gtk4::Label> = crate::testutil::descendants(flow.upcast_ref())
        .into_iter()
        .filter(|w| w.has_css_class("option-label"))
        .filter_map(|w| w.downcast::<gtk4::Label>().ok())
        .collect();
    assert!(labels.len() >= 3, "{} suggestions", labels.len());
    let (last, toggle) = labels
        .iter()
        .map(|l| (l, ancestor::<gtk4::ToggleButton>(l)))
        .find(|(_, t)| !t.is_active())
        .expect("a suggestion that is not chosen");
    press_reaches(&dialog, last, &toggle).unwrap_or_else(|e| panic!("rule suggestion: {e}"));
    let before = entry.text();
    toggle.emit_clicked();
    assert_ne!(
        entry.text(),
        before,
        "the suggestion did not fill the field"
    );
    dialog.destroy();
}

/// Checks that a toast clears the composer.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_toasts_clear_the_composer() {
    let ctx = crate::testutil::native_init();
    let mut history = vec![
        Envelope::new(Event::TurnStarted { model: None }),
        Envelope::new(Event::PlanUpdated {
            steps: vec![PlanStep {
                text: "Do the thing".into(),
                status: StepStatus::InProgress,
            }],
        }),
    ];
    history.push(item_started(
        "worker",
        ItemKind::Subagent,
        "Explore",
        serde_json::json!({"description": "Find the writers", "subagent_type": "Explore"}),
    ));
    history.push(
        Envelope::new(Event::QuestionRequested {
            source: Default::default(),
            questions: vec![Question {
                id: "q1".into(),
                header: "Approach".into(),
                question: "Which one?".into(),
                options: vec![],
                multi_select: false,
            }],
        })
        .request("q"),
    );
    for width in [360, 900] {
        let (window, view) = shown_view(width, &history, &ctx);
        let overlay = view
            .toast_overlay()
            .expect("the transcript's toast overlay");
        overlay.add_toast(
            adw::Toast::builder()
                .title("Copied the whole thing")
                .build(),
        );
        let on_screen = |overlay: &adw::ToastOverlay| {
            crate::testutil::descendants(overlay.upcast_ref())
                .into_iter()
                .any(|w| w.type_().name() == "AdwToastWidget" && w.is_mapped())
        };
        assert!(
            crate::testutil::pump_until(&ctx, 5, || on_screen(&overlay)),
            "the toast never appeared"
        );
        crate::testutil::settle(&ctx);
        let toast = crate::testutil::descendants(overlay.upcast_ref())
            .into_iter()
            .find(|w| w.type_().name() == "AdwToastWidget" && w.is_mapped())
            .expect("the toast is on screen");
        let toast_bounds = toast.compute_bounds(&window).expect("toast bounds");
        let bottom: gtk4::Box = find_with_class(&view, "chat-bottom");
        let bottom_bounds = bottom.compute_bounds(&window).expect("bottom bounds");
        assert!(
            bottom_bounds.height() > 40.0,
            "shelves and composer are up at {width}px"
        );
        assert!(
            toast_bounds.y() + toast_bounds.height() <= bottom_bounds.y() + 1.0,
            "the toast {toast_bounds:?} covers the shelves or composer {bottom_bounds:?} at {width}px"
        );
        crate::testutil::capture_window(&window, &format!("toast-{width}"));
        window.destroy();
    }
}

/// Checks that the cards of commands the user ran fit at every width and say how each one ended.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_shell_line_cards_fit_and_say_how_they_ended() {
    use agent_core::event::ItemStatus;
    use agent_core::shell_line::{item_input, outside_lock_input, EXITED_OK, OUTSIDE_LOCK};
    let ctx = crate::testutil::native_init();
    let line = |id: &str, input, status, output: &str, error: Option<&str>| {
        [
            Envelope::new(Event::ShellLine { sent: false }).item(id),
            item_started(id, ItemKind::Command, "Shell", input),
            Envelope::item_completed(id, status, Some(output), error),
        ]
    };
    let status = "On branch main\nChanges not staged for commit:\n\tmodified:   src/main.rs";
    let missing = "make: *** No rule to make target 'chekc'.  Stop.";
    let finished = (ItemStatus::Completed, status, None, EXITED_OK);
    let failed = (ItemStatus::Failed, missing, Some("exit code 2"), "Failed");
    for (name, command, (state, output, error, end), outside) in [
        ("finished", "git status", finished, false),
        ("failed", "make chekc", failed, false),
        ("finished-outside-lock", "git status", finished, true),
        ("failed-outside-lock", "make chekc", failed, true),
    ] {
        let input = if outside {
            outside_lock_input(command)
        } else {
            item_input(command)
        };
        for width in [360, 900] {
            let history = line("mine", input.clone(), state, output, error);
            let (window, view) = shown_view(width, &history, &ctx);
            assert!(window.width() <= width, "{name} widened {width}px");
            let shown: Vec<String> = crate::testutil::descendants(view.upcast_ref())
                .into_iter()
                .filter(|w| w.is_mapped())
                .filter_map(|w| w.downcast::<gtk4::Label>().ok())
                .filter(|l| !l.layout().is_ellipsized())
                .map(|l| l.text().to_string())
                .collect();
            let says = |text: &str| shown.iter().any(|l| l == text);
            assert!(says(end), "{name} at {width}px: {shown:?}");
            assert_eq!(says(OUTSIDE_LOCK), outside, "{name} at {width}px");
            crate::testutil::capture_window(&window, &format!("shell-line-{name}-{width}"));
            window.destroy();
        }
    }
}

/// Checks that the low-context offer fits at every width.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_the_context_offer_fits_at_every_width() {
    let ctx = crate::testutil::native_init();
    for width in [360, 900] {
        let (window, view) = shown_view(width, &demo::queue_envelopes(), &ctx);
        assert!(
            window.width() <= width,
            "the hidden offer widened the window"
        );
        view.apply(&Envelope::new(Event::UsageUpdated {
            used: 180_000,
            max: Some(200_000),
            auto_compact_at: None,
            estimated: false,
        }));
        assert!(view.context_offer().is_some(), "offered at {width}px");
        let mapped = || {
            crate::testutil::descendants(view.upcast_ref())
                .into_iter()
                .any(|w| w.has_css_class("context-offer") && w.is_mapped() && w.width() > 0)
        };
        assert!(
            crate::testutil::pump_until(&ctx, 5, mapped),
            "the offer never appeared at {width}px"
        );
        crate::testutil::settle(&ctx);
        let card: gtk4::Box = find_with_class(&view, "context-offer");
        assert!(window.width() <= width, "the offer widened the window");
        let bounds = card.compute_bounds(&window).expect("offer bounds");
        assert!(
            bounds.x() >= 0.0 && bounds.x() + bounds.width() <= width as f32 + 1.0,
            "the offer {bounds:?} spills out of {width}px"
        );
        crate::testutil::capture_window(&window, &format!("context-offer-{width}"));
        window.destroy();
    }
}

/// Checks that an unanswered Stop is shown with its time and can be ended from the keyboard.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_an_unanswered_stop_is_shown_and_can_be_ended_at_every_width() {
    use std::time::{Duration, Instant};
    let ctx = crate::testutil::native_init();
    for width in [360, 900] {
        let backend = StubBackend::new(Driver::Claude);
        backend.status.borrow_mut().running_turn = true;
        let view = ChatView::new(backend.clone());
        view.replay(&demo::queue_envelopes());
        view.apply(&Envelope::new(Event::TurnStarted { model: None }));
        let window = gtk4::Window::new();
        window.set_default_size(width, 760);
        window.set_child(Some(&view));
        window.present();
        settle(&ctx);
        let inner = view.inner().expect("view");
        let note = || inner.stop_note.shown();
        let card = || {
            crate::testutil::descendants(view.upcast_ref())
                .into_iter()
                .find(|w| w.has_css_class("stop-note") && w.is_mapped() && w.height() > 0)
        };
        assert_eq!(note(), None);

        ComposerHost::interrupt(inner.as_ref());
        assert_eq!(note(), None, "a fresh Stop shows nothing");
        let asked_ago = |secs| {
            let mut lifecycle = backend.lifecycle.get();
            lifecycle.stop_asked = Instant::now().checked_sub(Duration::from_secs(secs));
            assert!(lifecycle.stop_asked.is_some());
            backend.lifecycle.set(lifecycle);
            view.refresh_status();
        };
        asked_ago(117);
        assert_eq!(note(), None, "nothing is said before two minutes");
        assert!(crate::testutil::pump_until(&ctx, 10, || card().is_some()));
        let said = note().expect("the note");
        assert!(said.starts_with("You asked Claude to stop "), "{said}");
        assert!(said.ends_with("Claude has not answered yet."), "{said}");
        assert!(
            crate::testutil::pump_until(&ctx, 5, || note().is_some_and(|now| now != said)),
            "the time moves by itself"
        );

        asked_ago(185);
        settle(&ctx);
        crate::testutil::pump_until(&ctx, 1, || false);
        assert!(note().is_some_and(|said| said.contains(" 3 min ")));
        let card = card().expect("the note");
        let bounds = card.compute_bounds(&window).expect("note bounds");
        assert!(window.width() <= width, "the note widened the window");
        assert!(
            bounds.x() >= 0.0
                && bounds.x() + bounds.width() <= width as f32 + 1.0
                && bounds.y() + bounds.height() <= window.height() as f32,
            "the note {bounds:?} spills out of {width}px"
        );
        let end: gtk4::Button = crate::testutil::find_first(&card).expect("a button");
        assert_eq!(end.label().as_deref(), Some("End Claude"));
        assert!(crate::testutil::has_accessible_label(
            end.upcast_ref(),
            "End the Claude process"
        ));
        crate::testutil::capture_window(&window, &format!("stop-note-{width}"));

        inner.composer.grab_focus();
        let reached = (0..4).any(|_| {
            view.child_focus(gtk4::DirectionType::TabBackward);
            end.has_focus()
        });
        assert!(reached, "Shift+Tab reaches the button from the message box");
        assert_eq!(backend.ended.get(), 0);
        end.activate();
        assert!(crate::testutil::pump_until(&ctx, 5, || backend.ended.get() == 1));
        assert!(crate::testutil::pump_until(&ctx, 5, || !card.is_mapped()));
        assert_eq!(note(), None);
        let focus = gtk4::prelude::GtkWindowExt::focus(&window);
        assert!(
            focus.is_some_and(|w| w.is_ancestor(inner.composer.widget())),
            "the focus returns to the message box"
        );

        backend.status.borrow_mut().running_turn = true;
        asked_ago(185);
        assert!(note().is_some());
        backend.lifecycle.set(crate::chat::Lifecycle::default());
        view.refresh_status();
        assert_eq!(note(), None, "an answer takes the note away");
        window.destroy();
    }
}

/// Checks that the queue stays pinned and inside the viewport.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_queue_stays_pinned_and_contained() {
    let ctx = crate::testutil::native_init();
    for width in [360, 900] {
        let (window, view) = shown_view(width, &demo::queue_envelopes(), &ctx);
        let inner = view.inner().expect("view");
        {
            let model = inner.model.borrow();
            let order = model.order();
            assert_eq!(
                &order[order.len() - 2..],
                ["queue-1", "queue-2"],
                "the queued prompts are pinned at the tail, after the reply"
            );
        }
        assert!(window.width() <= width, "the queue widened the window");
        for id in ["queue-1", "queue-2"] {
            let (bounds, viewport) = inner
                .transcript
                .row_bounds_in_viewport(id)
                .unwrap_or_else(|| panic!("{id} is not in view at {width}px"));
            assert!(
                bounds.x() >= 0.0 && bounds.x() + bounds.width() <= viewport as f32 + 1.0,
                "{id} clipped at {width}px: {bounds:?} in {viewport}"
            );
            assert!(bounds.height() > 10.0, "{id} has a body");
        }
        let queued: Vec<gtk4::Label> = crate::testutil::descendants(view.upcast_ref())
            .into_iter()
            .filter(|w| w.has_css_class("queued"))
            .flat_map(|row| crate::testutil::descendants(&row))
            .filter_map(|w| w.downcast::<gtk4::Label>().ok())
            .collect();
        assert_eq!(queued.len(), 2, "two queued rows at {width}px");
        assert!(queued.iter().all(|l| l.is_selectable()));
        view.apply(&Envelope::item_started(
            "late-reply",
            ItemKind::AssistantMessage,
            "",
            None,
            None,
        ));
        let model = inner.model.borrow();
        let order = model.order();
        assert_eq!(
            &order[order.len() - 3..],
            ["late-reply", "queue-1", "queue-2"],
            "a later reply stays above the queue"
        );
        drop(model);
        crate::testutil::capture_window(&window, &format!("queue-{width}"));
        window.destroy();
    }
}

/// Checks that quick-reply chips fill the composer and send nothing.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_quick_reply_chips_fill_the_composer_and_send_nothing() {
    let ctx = crate::testutil::native_init();
    let backend = StubBackend::fixed(Driver::Codex);
    backend.panic_on_answer.set(true);
    let view = ChatView::new(backend.clone());
    let actions: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = actions.clone();
    view.connect_action(move |a| log.borrow_mut().push(format!("{a:?}")));
    let window = gtk4::Window::new();
    window.set_default_size(620, 560);
    window.set_child(Some(&view));
    window.present();
    crate::testutil::settle(&ctx);
    let inner = view.inner().expect("built view");

    let offer = |request: &str| {
        for event in [
            Event::TurnStarted { model: None },
            Event::ItemStarted {
                kind: ItemKind::AssistantMessage,
                title: String::new(),
                input: None,
                parent: None,
            },
        ] {
            view.apply(&Envelope::new(event).item("a1"));
        }
        view.apply(&Envelope::snapshot(
            "a1",
            StreamKind::Assistant,
            "Two layouts fit.\n\nWhich do you prefer?\n\n- Tabs on top\n- Tabs on the side",
        ));
        view.apply(&Envelope::turn_completed(
            agent_core::event::TurnState::Completed,
            None,
        ));
        view.apply(
            &Envelope::new(Event::QuestionRequested {
                source: agent_core::event::QuestionSource::Reply,
                questions: vec![Question {
                    id: "reply".into(),
                    header: "Quick replies".into(),
                    question: "Which do you prefer?".into(),
                    options: ["Tabs on top", "Tabs on the side"]
                        .iter()
                        .map(|o| QuestionOption {
                            label: (*o).into(),
                            description: None,
                            preview: None,
                        })
                        .collect(),
                    multi_select: false,
                }],
            })
            .request(request),
        );
        crate::testutil::settle(&ctx);
    };
    let chips = || -> Vec<gtk4::Button> {
        crate::testutil::descendants(view.upcast_ref())
            .into_iter()
            .filter(|w| w.has_css_class("quick-reply") && w.is_mapped())
            .filter_map(|w| w.downcast::<gtk4::Button>().ok())
            .collect()
    };
    let action = |title: &str| -> gtk4::Button {
        crate::testutil::descendants(view.upcast_ref())
            .into_iter()
            .filter(|w| w.has_css_class("quick-reply-action") && w.is_mapped())
            .filter_map(|w| w.downcast::<gtk4::Button>().ok())
            .find(|b| b.label().as_deref() == Some(title))
            .unwrap_or_else(|| panic!("no {title} button"))
    };

    offer("reply:a1");
    assert_eq!(chips().len(), 2, "one chip per option");
    assert!(
        !inner.interruption.revealer.reveals_child(),
        "a reply question never takes the shelf"
    );
    assert!(
        !matches!(
            inner.model.borrow().activity(false),
            model::Activity::NeedsAnswer
        ),
        "a reply question is not a needed answer"
    );
    crate::testutil::capture_window(&window, "quick-replies");

    chips()
        .into_iter()
        .find(|c| c.tooltip_text().as_deref() == Some("Tabs on the side"))
        .expect("the second option's chip")
        .emit_clicked();
    crate::testutil::settle(&ctx);
    assert_eq!(inner.composer.text(), "Tabs on the side");
    assert!(
        inner.composer.cursor_at_end(),
        "the cursor follows the text"
    );
    assert!(backend.sent.borrow().is_empty(), "a click sends nothing");
    assert_eq!(
        chips().len(),
        2,
        "the chips stay until a prompt, a turn or Dismiss"
    );

    action("Dismiss").emit_clicked();
    crate::testutil::settle(&ctx);
    assert!(chips().is_empty());
    assert!(backend.sent.borrow().is_empty());
    assert!(actions.borrow().is_empty(), "Dismiss changes no setting");

    offer("reply:a2");
    action("Don\u{2019}t Suggest These").emit_clicked();
    crate::testutil::settle(&ctx);
    assert!(chips().is_empty());
    assert_eq!(&*actions.borrow(), &["StopQuickReplies".to_owned()]);

    offer("reply:a3");
    view.apply(&Envelope::new(Event::TurnStarted { model: None }));
    crate::testutil::settle(&ctx);
    assert!(chips().is_empty());
    window.destroy();
}

/// Checks that the activity panel's cards fit and take the keyboard.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_agent_cards_fit_and_take_the_keyboard() {
    let ctx = crate::testutil::native_init();
    let warnings = crate::testutil::GtkWarningCapture::start();
    let agent = |id: &str, name: &str, task: &str| {
        item_started(
            id,
            ItemKind::Subagent,
            "Task",
            serde_json::json!({"subagent_type": name, "description": task}),
        )
    };
    let step = |parent: &str, command: &str| {
        Envelope::item_started(
            format!("{parent}-step"),
            ItemKind::Command,
            "Bash",
            Some(serde_json::json!({ "command": command })),
            Some(parent),
        )
    };
    for width in [360, 1000] {
        let (window, view) = shown_view(width, &[], &ctx);
        let inner = view.inner().expect("inner");
        view.apply(&Envelope::new(Event::TurnStarted { model: None }));
        for (id, name, task, command) in [
            (
                "a",
                "Explore",
                "Find every writer of the store",
                "rg write_atomic crates",
            ),
            (
                "b",
                "general-purpose",
                "Add the missing tests",
                "cargo test -p agent-kit store",
            ),
            ("c", "rust-reviewer", "Review the change", "git diff master"),
            ("d", "Explore", "Read the release notes", "ls docs/releases"),
            (
                "e",
                "a worker with a very long name indeed",
                "Nothing yet",
                "sleep 5",
            ),
        ] {
            view.apply(&agent(id, name, task));
            view.apply(&step(id, command));
        }
        inner.activity_panel.set_expanded(true);
        settle(&ctx);
        {
            let model = inner.model.borrow();
            let mut agents = model.subagents();
            agents[1].waiting_on_user = true;
            agents[2].status = model::ToolStatus::Completed;
            agents[3].status = model::ToolStatus::Failed;
            agents[4].lifecycle = Some(agent_core::event::WorkerState::Unknown);
            inner.activity_panel.set(&model, &agents);
        }
        assert!(
            crate::testutil::pump_until(&ctx, 5, || {
                inner.activity_panel.revealer().is_child_revealed()
            }),
            "the panel never opened at {width}px"
        );
        settle(&ctx);
        let least = |w: &gtk4::Widget| crate::testutil::min_size(w, gtk4::Orientation::Horizontal);
        assert!(
            window.width() <= width,
            "the panel widened the window to {}: it needs {}, the view {}",
            window.width(),
            least(inner.activity_panel.revealer().upcast_ref()),
            least(view.upcast_ref())
        );
        let session: gtk4::Box = find_with_class(inner.activity_panel.revealer(), "session-card");
        let canvas = session.parent().expect("the canvas");
        let cards: Vec<gtk4::Button> =
            std::iter::successors(session.next_sibling(), |w| w.next_sibling())
                .filter_map(|w| w.downcast().ok())
                .collect();
        let states: Vec<String> = cards
            .iter()
            .map(|c| {
                crate::testutil::find_by_class::<gtk4::Label>(c.upcast_ref(), "agent-card-state")
                    .expect("the state label")
                    .text()
                    .into()
            })
            .collect();
        assert!(
            cards[0].has_css_class("glow-agent"),
            "the running card glows, which its empty state word leaves to"
        );
        assert!(
            cards[1..].iter().all(|c| !c.has_css_class("glow-agent")),
            "no other card glows"
        );
        assert_eq!(
            states,
            ["", "waiting on you", "completed", "failed", "unknown"]
        );
        let bounds: Vec<_> = std::iter::once(session.upcast_ref::<gtk4::Widget>())
            .chain(cards.iter().map(|c| c.upcast_ref()))
            .map(|w| w.compute_bounds(&canvas).expect("card bounds"))
            .collect();
        for (i, b) in bounds.iter().enumerate() {
            assert!(
                b.x() >= 0.0 && b.x() + b.width() <= canvas.width() as f32,
                "card {i} {b:?} spills out of the panel at {width}px"
            );
            for other in &bounds[i + 1..] {
                assert!(b.intersection(other).is_none(), "{b:?} over {other:?}");
            }
        }
        cards[0].grab_focus();
        for next in &cards[1..] {
            assert!(canvas.child_focus(gtk4::DirectionType::TabForward));
            assert!(next.has_focus(), "Tab skipped a card at {width}px");
        }
        cards[1].grab_focus();
        gtk4::prelude::GtkWindowExt::set_focus_visible(&window, true);
        settle(&ctx);
        crate::testutil::capture_window(&window, &format!("activity-panel-{width}"));
        crate::palette::apply(
            crate::config::ThemeChoice::AgentTerminalLight,
            crate::config::ThemePair::default(),
        );
        settle(&ctx);
        crate::testutil::capture_window(&window, &format!("activity-panel-{width}-light"));
        crate::palette::apply(
            crate::config::ThemeChoice::AgentTerminal,
            crate::config::ThemePair::default(),
        );

        {
            let model = inner.model.borrow();
            let mut agents = model.subagents();
            agents[2].parent = Some("a".into());
            agents[3].parent = Some("c".into());
            inner.activity_panel.set(&model, &agents);
        }
        settle(&ctx);
        let at = |i: usize| cards[i].compute_bounds(&canvas).expect("card bounds");
        for (child, starter) in [(2, 0), (3, 2)] {
            assert!(
                at(child).y() >= at(starter).y() + at(starter).height(),
                "card {child} is not below {starter} at {width}px"
            );
        }
        for (i, j) in (0..5).flat_map(|i| (i + 1..5).map(move |j| (i, j))) {
            assert!(
                at(i).intersection(&at(j)).is_none(),
                "{i} over {j} at {width}px"
            );
        }
        crate::testutil::capture_window(&window, &format!("activity-panel-{width}-nested"));
        cards[0].grab_focus();
        match crate::testutil::XKeyboard::open(&window) {
            Ok(keyboard) => {
                use gtk4::gdk::Key;
                use gtk4::glib::translate::IntoGlib;
                for (key, to) in [
                    (Key::Down, 2),
                    (Key::Down, 3),
                    (Key::Right, 3),
                    (Key::Up, 2),
                    (Key::Up, 0),
                    (Key::Right, 1),
                    (Key::Right, 4),
                    (Key::Left, 1),
                ] {
                    keyboard.tap(u64::from(key.into_glib()), false);
                    settle(&ctx);
                    assert!(cards[to].has_focus(), "{key:?} did not go to {to}");
                }
            }
            Err(why) => {
                assert!(
                    !crate::testutil::real_keys_required(),
                    "no key presses: {why}"
                );
                eprintln!("SKIPPED the arrow keys: {why}");
            }
        }
        window.destroy();
    }
    let warnings = warnings.take();
    assert!(warnings.is_empty(), "{warnings:#?}");
}

/// Checks that a message runs along its line once and stops.
#[test]
#[ignore = "native GTK; run alone in an isolated display"]
fn native_a_message_runs_along_its_line_once_and_stops() {
    use super::activity_panel::{Key, News};
    use super::card_canvas::Way;
    let ctx = crate::testutil::native_init();
    let settings = gtk4::Settings::default().expect("settings");
    let animations = settings.is_gtk_enable_animations();
    settings.set_gtk_enable_animations(true);
    let agent = |id: &str| {
        item_started(
            id,
            ItemKind::Subagent,
            "Task",
            serde_json::json!({"subagent_type": "Explore", "description": "Look"}),
        )
    };
    let (window, view) = shown_view(700, &[], &ctx);
    let inner = view.inner().expect("inner");
    let panel = inner.activity_panel.clone();
    panel.set_beat(std::time::Duration::from_secs(3600));
    let key = Key::Agent("a".to_owned());
    panel.set_expanded(true);
    view.apply(&Envelope::new(Event::TurnStarted { model: None }));

    let until = |what: &str, f: &dyn Fn() -> bool| {
        assert!(crate::testutil::pump_until(&ctx, 5, f), "{what}");
    };
    let over = || panel.pulses() == (Vec::new(), false);
    view.apply(&agent("a"));
    until("starting it sent nothing down", &|| {
        panel.pulses() == (vec![(key.clone(), Way::Down)], true)
    });
    until("the frame clock runs on after the pulse", &over);

    view.apply(&agent("a"));
    view.refresh_status();
    inner.refresh_subagents(&[]);
    assert!(over());

    for _ in 0..20 {
        panel.tell(News::Told("a".to_owned()));
        panel.tell(News::Said("a".to_owned()));
        inner.refresh_subagents(&[]);
    }
    let both = [Way::Down, Way::Up].map(|way| (key.clone(), way));
    assert_eq!(panel.pulses(), (both.to_vec(), true));
    until("a burst left something behind", &over);

    view.apply(&Envelope::item_completed(
        "a",
        agent_core::event::ItemStatus::Completed,
        None,
        None,
    ));
    until("its end sent nothing up", &|| {
        panel.pulses().0 == [(key.clone(), Way::Up)]
    });
    let session: gtk4::Box = find_with_class(panel.revealer(), "session-card");
    let card = session.next_sibling().expect("the card");
    assert!(card.has_css_class("ended-well"));
    until("it stayed outlined", &|| !card.has_css_class("ended-well"));
    until("the end's pulse stayed", &over);

    settings.set_gtk_enable_animations(false);
    panel.tell(News::Told("a".to_owned()));
    inner.refresh_subagents(&[]);
    assert_eq!(panel.pulses(), (vec![(key.clone(), Way::Down)], false));
    settle(&ctx);
    crate::testutil::capture_window(&window, "activity-panel-lit");
    until("the line stayed lit", &over);
    settings.set_gtk_enable_animations(true);
    panel.tell(News::Told("a".to_owned()));
    inner.refresh_subagents(&[]);
    assert!(panel.pulses().1);
    settings.set_gtk_enable_animations(false);
    until("the frame clock ran on with animations off", &|| {
        !panel.pulses().1
    });
    assert_eq!(panel.pulses().0.len(), 1, "lit instead");
    until("the line stayed lit", &over);
    settings.set_gtk_enable_animations(true);

    let command = |text: &str| {
        Envelope::new(Event::ContentDelta {
            stream: StreamKind::ToolInput,
            text: text.to_owned(),
        })
        .item("sh")
    };
    let empty = serde_json::json!({});
    view.apply(&item_started("sh", ItemKind::Command, "Bash", empty));
    view.apply(&command("{\"command\": \"codex exec "));
    settle(&ctx);
    assert!(over());
    view.apply(&command("'look around'\"}"));
    until("launching it sent nothing down", &|| {
        panel.pulses().0 == [(Key::Agent("sh".to_owned()), Way::Down)]
    });
    until("the launch's pulse stayed", &over);
    view.apply(&Envelope::item_completed(
        "sh",
        agent_core::event::ItemStatus::Completed,
        None,
        None,
    ));
    until("its end sent nothing up", &|| {
        panel.pulses().0 == [(Key::Agent("sh".to_owned()), Way::Up)]
    });
    until("the end's pulse stayed", &over);

    panel.tell(News::Told("a".to_owned()));
    inner.refresh_subagents(&[]);
    assert!(panel.pulses().1);
    panel.set_expanded(false);
    until("it ran on in a closed panel", &over);
    panel.tell(News::Told("a".to_owned()));
    inner.refresh_subagents(&[]);
    assert!(over());
    window.destroy();

    let (window, view) = shown_view(700, &[agent("a")], &ctx);
    let inner = view.inner().expect("inner");
    inner.activity_panel.set_expanded(true);
    for _ in 0..5 {
        settle(&ctx);
        assert_eq!(inner.activity_panel.pulses(), (Vec::new(), false));
    }
    window.destroy();
    settings.set_gtk_enable_animations(animations);
}

/// Checks that a dozen cards stay readable in a small window.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_a_dozen_cards_stay_readable_in_a_small_window() {
    let ctx = crate::testutil::native_init();
    for (width, height, scale) in [
        (360, 294, 1.0),
        (360, 560, 1.0),
        (900, 760, 1.0),
        (600, 560, 2.0),
        (900, 900, crate::style::TEXT_SCALE_RANGE.1),
    ] {
        let at = format!("{width}x{height} at {scale}");
        let (window, view) = shown_view(width, &demo::queue_envelopes(), &ctx);
        window.set_default_size(width, height);
        view.set_text_scale(scale);
        if let Ok(pointer) = crate::testutil::XKeyboard::open(&window) {
            pointer.point(&window, 1.0, 1.0);
        }
        settle(&ctx);
        let before = (window.width(), window.height());
        let inner = view.inner().expect("inner");
        let panel = inner.activity_panel.clone();
        view.apply(&Envelope::new(Event::TurnStarted { model: None }));
        for i in 0..12 {
            let parent = [1, 2, 5, 7, 8].contains(&i).then(|| format!("w{}", i / 2));
            view.apply(&Envelope::item_started(
                format!("w{i}"),
                ItemKind::Subagent,
                "Task",
                Some(serde_json::json!({"subagent_type": "Explore", "description": "Look around"})),
                parent.as_deref(),
            ));
        }
        panel.set_expanded(true);
        let show = |waiting: Option<usize>| {
            let model = inner.model.borrow();
            let mut agents = model.subagents();
            if let Some(i) = waiting {
                agents[i].waiting_on_user = true;
            }
            panel.set(&model, &agents);
        };
        show(None);
        assert!(crate::testutil::pump_until(&ctx, 5, || {
            panel.revealer().is_child_revealed()
        }));
        settle(&ctx);
        crate::testutil::capture_window(&window, &format!("activity-panel-dozen-{width}-{height}"));
        assert_eq!(window.width(), before.0, "{at}: it grew wider");
        assert!(
            window.height() == before.1.max(400) || window.height() <= 400,
            "{at}: it grew to {}",
            window.height()
        );

        let session: gtk4::Box = find_with_class(panel.revealer(), "session-card");
        let canvas = session.parent().expect("the canvas");
        let scroller: gtk4::ScrolledWindow = ancestor(&canvas);
        let cards: Vec<gtk4::Button> =
            std::iter::successors(session.next_sibling(), |w| w.next_sibling())
                .filter_map(|w| w.downcast().ok())
                .collect();
        assert!(cards.len() >= 12, "{at}");
        let bounds: Vec<_> = cards
            .iter()
            .map(|c| c.compute_bounds(&canvas).expect("card bounds"))
            .collect();
        for (i, b) in bounds.iter().enumerate() {
            let inside = b.x() >= 0.0 && b.x() + b.width() <= canvas.width() as f32;
            assert!(inside, "{at}: card {i} {b:?} spills out");
            for other in &bounds[i + 1..] {
                assert!(
                    b.intersection(other).is_none(),
                    "{at}: {b:?} over {other:?}"
                );
            }
        }
        let place = |w: &gtk4::Widget| w.compute_bounds(&window).expect("bounds");
        let composer = place(inner.composer.widget().upcast_ref());
        assert!(
            composer.y() + composer.height() <= window.height() as f32 + 1.0,
            "{at}: the message box is pushed out: {composer:?}"
        );
        let talk = place(inner.transcript.widget().upcast_ref()).height();
        println!("{at}: conversation {talk}, panel {}", scroller.height());
        let least = if height < 400 { 40.0 } else { 80.0 };
        assert!(talk >= least, "{at}: the conversation is left {talk} px");

        let seen = |card: &gtk4::Button| {
            let b = card.compute_bounds(&scroller).expect("bounds");
            let middle = b.y() + b.height() / 2.0;
            middle >= 0.0 && middle <= scroller.height() as f32
        };
        let until = |what: &str, f: &dyn Fn() -> bool| {
            assert!(crate::testutil::pump_until(&ctx, 5, f), "{at}: {what}");
        };
        let last = cards.len() - 1;
        assert!(!seen(&cards[last]), "{at}: nothing to scroll");
        for card in &cards {
            card.grab_focus();
            until("the focused card stayed out of view", &|| seen(card));
        }
        let top = || scroller.vadjustment().set_value(0.0);
        top();
        show(Some(11));
        settle(&ctx);
        assert_eq!(scroller.vadjustment().value(), 0.0, "{at}: moved in use");
        show(None);
        gtk4::prelude::GtkWindowExt::set_focus(&window, gtk4::Widget::NONE);
        show(Some(11));
        until("the waiting card stayed out of view", &|| {
            seen(&cards[last])
        });
        show(None);
        top();
        settle(&ctx);
        show(Some(11));
        cards[0].grab_focus();
        settle(&ctx);
        assert!(seen(&cards[0]), "{at}: scrolled away from the focus");
        gtk4::prelude::GtkWindowExt::set_focus(&window, gtk4::Widget::NONE);
        panel.set_expanded(false);
        settle(&ctx);
        top();
        panel.set_expanded(true);
        until("opened, the waiting card is out of view", &|| {
            canvas.is_mapped() && seen(&cards[last])
        });
        view.set_text_scale(1.0);
        window.destroy();
    }
}

/// Builds question cards of each kind.
fn kinds_of_question() -> Vec<Envelope> {
    let options = |labels: &[&str]| {
        labels
            .iter()
            .map(|l| QuestionOption {
                label: (*l).to_owned(),
                description: None,
                preview: None,
            })
            .collect()
    };
    vec![Envelope::new(Event::QuestionRequested {
        source: Default::default(),
        questions: vec![
            Question {
                id: "one".into(),
                header: "Approach".into(),
                question: "Which approach?".into(),
                options: options(&["First", "Second"]),
                multi_select: false,
            },
            Question {
                id: "many".into(),
                header: "Coverage".into(),
                question: "Which writers?".into(),
                options: options(&["Save", "Migrate", "Export"]),
                multi_select: true,
            },
        ],
    })
    .request("kinds")]
}

/// Checks that a question's preview shows in the transcript at both widths.
#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_a_question_preview_shows_in_the_transcript_at_both_widths() {
    let ctx = crate::testutil::native_init();
    let preview =
        "Backlog outline\n  Epic A\n    T-1  Load the store   [3]\n    T-2  Save drafts      [5]";
    let mut history = kinds_of_question();
    if let Event::QuestionRequested { questions, .. } = &mut history[0].event {
        questions[0].options[0].preview = Some(preview.into());
    }
    for width in [900, 420] {
        let warnings = crate::testutil::GtkWarningCapture::start();
        let (window, view) = shown_view(width, &history, &ctx);
        let first: gtk4::ToggleButton =
            crate::testutil::find_all_by_class(view.upcast_ref(), "option-button").remove(0);
        first.grab_focus();
        settle(&ctx);
        let shown: Vec<String> = crate::testutil::find_all::<gtk4::Label>(view.upcast_ref())
            .iter()
            .filter(|l| l.is_mapped())
            .map(|l| l.text().to_string())
            .collect();
        assert!(shown.iter().any(|t| t == preview), "{width}px: {shown:?}");
        crate::testutil::capture_window(&window, &format!("question-preview-styled-{width}"));
        assert_eq!(warnings.take(), Vec::<String>::new(), "{width}px");
        window.destroy();
        settle(&ctx);
    }
}

#[test]
#[ignore = "native GTK layout; run alone in an isolated display"]
fn native_question_options_read_as_radio_or_check_boxes() {
    let ctx = crate::testutil::native_init();
    let warnings = crate::testutil::GtkWarningCapture::start();
    let (window, view) = shown_view(900, &kinds_of_question(), &ctx);
    let toggles: Vec<gtk4::ToggleButton> =
        crate::testutil::find_all_by_class(view.upcast_ref(), "option-button");
    assert_eq!(toggles.len(), 5);
    let (single, multi) = toggles.split_at(2);

    let hints: Vec<String> =
        crate::testutil::find_all_by_class::<gtk4::Label>(view.upcast_ref(), "question-hint")
            .iter()
            .map(|l| l.text().to_string())
            .collect();
    assert_eq!(hints, ["Choose one", "Choose any"]);

    for b in single {
        assert_eq!(b.accessible_role(), gtk4::AccessibleRole::Radio);
    }
    for b in multi {
        assert_eq!(b.accessible_role(), gtk4::AccessibleRole::Checkbox);
    }
    let shape = |b: &gtk4::ToggleButton, class: &str| {
        !crate::testutil::find_all_by_class::<gtk4::Box>(b.upcast_ref(), class).is_empty()
    };
    assert!(single.iter().all(|b| shape(b, "choice-radio")));
    assert!(multi.iter().all(|b| shape(b, "choice-check")));

    let send: gtk4::Button = crate::testutil::find_all::<gtk4::Button>(view.upcast_ref())
        .into_iter()
        .find(|b| b.label().as_deref() == Some("Send answers"))
        .expect("the send button");
    assert!(!send.is_sensitive());
    let checked = |b: &gtk4::ToggleButton| shape(b, "checked");

    single[0].emit_clicked();
    assert!(single[0].is_active() && checked(&single[0]));
    single[1].emit_clicked();
    assert!(single[1].is_active() && checked(&single[1]));
    assert!(!single[0].is_active() && !checked(&single[0]));
    assert!(!send.is_sensitive(), "the second question is unanswered");

    multi[0].emit_clicked();
    multi[2].emit_clicked();
    assert!(multi[0].is_active() && multi[2].is_active() && !multi[1].is_active());
    assert!(checked(&multi[0]) && checked(&multi[2]) && !checked(&multi[1]));
    assert!(send.is_sensitive());
    crate::testutil::settle(&ctx);
    crate::testutil::capture_window(&window, "question-kinds");
    multi[0].emit_clicked();
    multi[2].emit_clicked();
    assert!(!send.is_sensitive(), "nothing is chosen for the second");

    assert_eq!(warnings.take(), Vec::<String>::new());
    window.destroy();
    settle(&ctx);
}
