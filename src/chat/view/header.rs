//! The strip at the top of the chat view: agent + model chip, mode dropdown, the thread's
//! activity (its turn and its background work) and the context gauge.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use agent_core::adapter::{Driver, Mode};

use super::cards::{accent_class, label, wrapped_text};
use super::model::{Activity, Gauge};
use agent_core::context_meter::{
    actions as meter_actions, ActionRow, ContextMeter, ContextState, ContextWarning, Level,
    MeterAction,
};

/// Hookless agy cannot enforce a new policy mid-turn without interrupting it.
pub fn confirm_mode_switch(parent: &impl IsA<gtk4::Widget>, then: impl Fn() + 'static) {
    let dialog = crate::dialogs::confirm_dialog(
        "Change Antigravity mode now?",
        "Antigravity is still working without its approval hook. Changing mode interrupts \
          this turn and continues the unfinished task in the selected mode. Any approval \
          or question waiting for your answer is cancelled; the new turn can ask again.",
        ("cancel", "Keep Waiting"),
        ("switch", "Switch and Continue"),
        adw::ResponseAppearance::Destructive,
        false,
    );
    dialog.connect_response(None, move |_, response| {
        if response == "switch" {
            then();
        }
    });
    dialog.present(Some(parent));
}

/// Dropdown order of the modes. Driven by index both ways; the guard test keeps it complete.
/// The dangerous one is last, below a divider ([`mode_factory`]).
pub const MODES: [Mode; 4] = [Mode::Ask, Mode::AcceptEdits, Mode::Plan, Mode::Bypass];

/// The names the narrow header uses, in [`MODES`] order.
const SHORT_NAMES: [&str; 4] = ["Ask", "Accept", "Plan", "Danger"];

pub fn mode_index(mode: Mode) -> u32 {
    match mode {
        Mode::Ask => 0,
        Mode::AcceptEdits => 1,
        Mode::Plan => 2,
        Mode::Bypass => 3,
    }
}

/// Draws the mode names: the dangerous mode with a warning icon in danger colours and, in the
/// popup's list (`list`), a divider above it.
fn mode_factory(list: bool) -> gtk4::SignalListItemFactory {
    let factory = gtk4::SignalListItemFactory::new();
    factory.connect_setup(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk4::ListItem>() else {
            return;
        };
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let divider = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        divider.add_css_class("mode-divider");
        divider.set_visible(false);
        column.append(&divider);
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let icon = gtk4::Image::from_icon_name("at-dialog-warning-symbolic");
        icon.set_visible(false);
        row.append(&icon);
        let text = label("", &[]);
        text.set_hexpand(true);
        text.set_xalign(0.0);
        row.append(&text);
        // GTK's own list marks the current mode; a custom factory has to do it itself.
        let check = gtk4::Image::from_icon_name("at-object-select-symbolic");
        check.set_visible(false);
        if list {
            item.property_expression("selected")
                .bind(&check, "visible", gtk4::Widget::NONE);
        }
        row.append(&check);
        column.append(&row);
        item.set_child(Some(&column));
    });
    factory.connect_bind(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk4::ListItem>() else {
            return;
        };
        let Some(column) = item.child() else { return };
        let (Some(divider), Some(row)) = (column.first_child(), column.last_child()) else {
            return;
        };
        let (Some(icon), Some(text)) = (
            row.first_child(),
            row.first_child().and_then(|i| i.next_sibling()),
        ) else {
            return;
        };
        let Some(text) = text.downcast_ref::<gtk4::Label>() else {
            return;
        };
        let name = item
            .item()
            .and_downcast::<gtk4::StringObject>()
            .map(|s| s.string());
        text.set_text(name.as_deref().unwrap_or(""));
        let danger = item.position() == mode_index(Mode::Bypass);
        divider.set_visible(list && danger);
        icon.set_visible(danger);
        if danger {
            row.add_css_class("mode-danger-row");
        } else {
            row.remove_css_class("mode-danger-row");
        }
    });
    factory
}

/// Gauge fill (0..=1) and the auto-compact threshold as a fraction, when known.
pub fn gauge_fraction(g: &Gauge) -> Option<(f64, Option<f64>)> {
    g.meter().bar()
}

/// The button's text: "N% left", or a dim "context ?" when the window is not known.
#[cfg(test)]
pub fn gauge_text(g: &Gauge) -> String {
    g.meter().text()
}

/// What the window holds, "50k / 200k" or "1.2k tokens" (the `/context` panel's big number).
pub fn gauge_used_text(g: &Gauge) -> String {
    g.meter().used_text()
}

/// The gauge's tooltip. With no known window it says so, so a tooltip from an earlier reading
/// never outlives the bar it described.
#[cfg(test)]
pub fn gauge_tooltip(g: &Gauge) -> String {
    g.meter().tooltip()
}

/// The header's own width breakpoints (sp), widest first. Each drops more of the strip, so it
/// fits the thread at any window size: the activity's words, then the usage meter and the context
/// gauge, then the sub-agents button and the model's name, with tighter spacing.
// With explicit active/history counts the complete strip measures 956 px.
// Drop the activity's words before that width; the usage meter stays until the gauge goes.
const HIDE_ACTIVITY_WORDS_BELOW: f64 = 976.0;
// The complete strip measures 741 px with a thread sidebar open. Hide the gauge before the
// content pane reaches that size so its parent never has to expand beyond the window.
const HIDE_GAUGE_BELOW: f64 = 760.0;
// Without the gauge, the strip (the view switch included) measures 530 px under libadwaita 1.5.
// Go compact with room to spare, so a header just wider than that never holds a strip it cannot.
const COMPACT_BELOW: f64 = 560.0;
/// The narrowest the strip supports: the whole window at its minimum.
const MIN_WIDTH: i32 = 340;

type MeterHandler = Rc<RefCell<Option<Rc<dyn Fn(MeterAction)>>>>;

/// What the gauge opens: the numbers and state, then Compact, Continue and the breakdown. Each
/// row is a labelled button with its reason underneath while it is off.
struct GaugePopover {
    popover: gtk4::Popover,
    summary: gtk4::Label,
    detail: gtk4::Label,
    rows: Vec<(MeterAction, gtk4::Button, gtk4::Label)>,
    handler: MeterHandler,
}

impl GaugePopover {
    fn new() -> Self {
        let content = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        for set in [
            gtk4::Box::set_margin_top,
            gtk4::Box::set_margin_bottom,
            gtk4::Box::set_margin_start,
            gtk4::Box::set_margin_end,
        ] {
            set(&content, 10);
        }
        let summary = label("", &["heading"]);
        summary.set_halign(gtk4::Align::Start);
        let detail = wrapped_text("", &["dim-label"]);
        detail.set_max_width_chars(40);
        content.append(&summary);
        content.append(&detail);
        let popover = gtk4::Popover::new();
        let handler: MeterHandler = Rc::new(RefCell::new(None));
        let mut rows = Vec::new();
        for action in MeterAction::ALL {
            let button = gtk4::Button::with_label("");
            button.add_css_class("flat");
            if let Some(l) = button.child().and_downcast::<gtk4::Label>() {
                l.set_halign(gtk4::Align::Start);
            }
            let reason = wrapped_text("", &["dim-label"]);
            reason.set_max_width_chars(40);
            reason.set_visible(false);
            button.connect_clicked({
                let (handler, popover) = (handler.clone(), popover.downgrade());
                move |_| {
                    if let Some(p) = popover.upgrade() {
                        p.popdown();
                    }
                    let f = handler.borrow().clone();
                    if let Some(f) = f {
                        f(action);
                    }
                }
            });
            content.append(&button);
            content.append(&reason);
            rows.push((action, button, reason));
        }
        popover.set_child(Some(&content));
        Self {
            popover,
            summary,
            detail,
            rows,
            handler,
        }
    }

    fn show(&self, m: &ContextMeter) {
        self.summary.set_text(&m.summary());
        match m.state() {
            ContextState::Known { level, .. } => {
                self.detail
                    .set_text(&format!("{}\n{}", m.tooltip(), level.phrase()));
            }
            ContextState::Unknown => self.detail.set_text(&m.tooltip()),
        }
    }

    fn set_actions(&self, actions: &[ActionRow]) {
        // A row the agent has no use for (Compact with no native command) is not shown.
        for (action, button, reason) in &self.rows {
            if !actions.iter().any(|r| r.action == *action) {
                button.set_visible(false);
                reason.set_visible(false);
            }
        }
        for row in actions {
            let Some((_, button, reason)) = self.rows.iter().find(|(a, ..)| *a == row.action)
            else {
                continue;
            };
            button.set_visible(true);
            button.set_label(&row.label);
            if let Some(l) = button.child().and_downcast::<gtk4::Label>() {
                l.set_halign(gtk4::Align::Start);
            }
            button.set_sensitive(row.enabled);
            reason.set_text(row.reason.as_deref().unwrap_or(""));
            reason.set_visible(row.reason.is_some());
        }
    }
}

pub struct Header {
    /// What the view packs: the strip in its breakpoint bin.
    pub bin: adw::BreakpointBin,
    root: gtk4::Box,
    pub chip: gtk4::Button,
    brand: gtk4::Image,
    agent: gtk4::Label,
    model: gtk4::Label,
    pub mode: gtk4::DropDown,
    pending_mode: gtk4::Label,
    /// Set while the view changes the dropdown itself, so that is not taken as a user choice.
    pub mode_guard: Rc<Cell<bool>>,
    breakpoints: [adw::Breakpoint; 3],
    /// The "Extra access" chip: shown while the user has granted Codex session-long access.
    access: gtk4::MenuButton,
    access_list: gtk4::Label,
    shown_access: RefCell<Vec<String>>,
    activity: gtk4::Box,
    /// Where [`Self::set_usage`] and [`Self::set_subagents`] put their widgets, so the
    /// breakpoints can drop each.
    usage_slot: gtk4::Box,
    subagent_slot: gtk4::Box,
    view_slot: gtk4::Box,
    activity_text: gtk4::Label,
    /// Process lifecycle hints stay visible when breakpoints hide ordinary work details.
    lifecycle_text: gtk4::Label,
    spinner: gtk4::Spinner,
    /// The status the header shows now.
    shown: RefCell<Activity>,
    pub gauge: gtk4::MenuButton,
    level: gtk4::LevelBar,
    gauge_label: gtk4::Label,
    gauge_pop: GaugePopover,
    /// The warning threshold the bar is drawn against.
    warning: Cell<ContextWarning>,
    last_driver: Cell<Option<Driver>>,
    steady_height: Rc<Cell<i32>>,
}

/// Fits `bin`'s height request to `root`'s minimum height. Steady strip changes (items coming and
/// going across turns or breakpoints) ratchet `steady_height` upward so the header does not jump
/// by a few pixels, while transient multi-line states (`pending_mode`) release their extra height
/// once cleared.
fn fit_height(
    bin: &adw::BreakpointBin,
    root: &gtk4::Box,
    pending_mode: &gtk4::Label,
    steady_height: &Cell<i32>,
) {
    let needed = root.measure(gtk4::Orientation::Vertical, -1).0;
    if !pending_mode.is_visible() && needed > steady_height.get() {
        steady_height.set(needed);
    }
    let target = needed.max(steady_height.get());
    if target != bin.height_request() {
        bin.set_height_request(target);
    }
}

/// The effort the chip adds after the model, if any: not when the model's id already ends with
/// it (agy composes `<base>-<effort>`), nor when there is none.
fn chip_effort<'a>(model_text: &str, effort: Option<&'a str>) -> Option<&'a str> {
    let effort = effort.filter(|e| !e.is_empty())?;
    let base = model_text.trim_end_matches(" (pending)");
    (!base.ends_with(&format!("-{effort}"))).then_some(effort)
}

fn set_mode_names(mode: &gtk4::DropDown, guard: &Cell<bool>, names: &[&str]) {
    let selected = mode.selected();
    guard.set(true);
    mode.set_model(Some(&gtk4::StringList::new(names)));
    mode.set_selected(selected);
    guard.set(false);
}

impl Header {
    /// Re-fits the bin to the strip after its contents changed (see [`fit_height`]).
    pub fn fit_height(&self) {
        fit_height(
            &self.bin,
            &self.root,
            &self.pending_mode,
            &self.steady_height,
        );
    }

    /// A callback for widgets placed in the strip that change size on their own (the usage
    /// meter): re-fits the bin, holding it weakly.
    pub fn refitter(&self) -> impl Fn() + 'static {
        let (bin, root, pending_mode) = (
            self.bin.downgrade(),
            self.root.downgrade(),
            self.pending_mode.downgrade(),
        );
        let steady_height = self.steady_height.clone();
        move || {
            if let (Some(bin), Some(root), Some(pending_mode)) =
                (bin.upgrade(), root.upgrade(), pending_mode.upgrade())
            {
                fit_height(&bin, &root, &pending_mode, &steady_height);
            }
        }
    }

    pub fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        root.add_css_class("chat-header");

        let chip = gtk4::Button::new();
        chip.add_css_class("agent-chip");
        chip.set_valign(gtk4::Align::Center);
        chip.set_tooltip_text(Some(
            "Switch model or agent in this thread; stops the current turn (/model)",
        ));
        let chip_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let brand = gtk4::Image::new();
        brand.set_pixel_size(14);
        brand.add_css_class("accent-dot");
        let agent = label("", &["chip-agent"]);
        agent.set_single_line_mode(true);
        let model = label("", &["chip-model"]);
        model.set_single_line_mode(true);
        model.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        model.set_max_width_chars(40);
        chip_box.append(&brand);
        chip_box.append(&agent);
        chip_box.append(&model);
        chip_box.append(&gtk4::Image::from_icon_name("at-pan-down-symbolic"));
        chip.set_child(Some(&chip_box));
        root.append(&chip);

        let names: Vec<&str> = MODES.iter().map(|m| m.label()).collect();
        let mode = gtk4::DropDown::from_strings(&names);
        mode.set_factory(Some(&mode_factory(false)));
        mode.set_list_factory(Some(&mode_factory(true)));
        let mode_guard = Rc::new(Cell::new(false));
        mode.add_css_class("mode-dropdown");
        mode.set_tooltip_text(Some("Interaction mode (/mode)"));
        let mode_box = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        mode_box.set_valign(gtk4::Align::Center);
        mode_box.append(&mode);
        let pending_mode = wrapped_text("", &["dim-label"]);
        pending_mode.set_max_width_chars(18);
        pending_mode.set_visible(false);
        mode_box.append(&pending_mode);
        root.append(&mode_box);
        // The Conversation / Map switch: never dropped as the strip narrows.
        let view_slot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        view_slot.set_valign(gtk4::Align::Center);
        root.append(&view_slot);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        root.append(&spacer);

        // What the user allowed Codex beyond its usual limits for this session. A menu button,
        // so the list is one keypress away, not only in a tooltip.
        let access = gtk4::MenuButton::new();
        access.add_css_class("flat");
        access.add_css_class("extra-access");
        access.set_valign(gtk4::Align::Center);
        let access_inner = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        access_inner.append(&gtk4::Image::from_icon_name("at-security-medium-symbolic"));
        let access_text = label("Extra access", &["extra-access-text"]);
        access_inner.append(&access_text);
        access.set_child(Some(&access_inner));
        let access_list = wrapped_text("", &["extra-access-list"]);
        access_list.set_max_width_chars(48);
        access_list.set_selectable(false);
        let access_pop_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        access_pop_box.set_margin_top(8);
        access_pop_box.set_margin_bottom(8);
        access_pop_box.set_margin_start(10);
        access_pop_box.set_margin_end(10);
        access_pop_box.append(&label(
            "Allowed for this Codex session",
            &["extra-access-title"],
        ));
        access_pop_box.append(&access_list);
        access_pop_box.append(&label(
            "This lasts until this thread's Codex session restarts.",
            &["dim-label"],
        ));
        let access_pop = gtk4::Popover::new();
        access_pop.set_child(Some(&access_pop_box));
        access.set_popover(Some(&access_pop));
        access.set_visible(false);
        root.append(&access);

        let activity = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        activity.add_css_class("activity");
        activity.set_valign(gtk4::Align::Center);
        let spinner = gtk4::Spinner::new();
        activity.append(&spinner);
        let activity_text = label("", &["activity-text"]);
        activity_text.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        activity_text.set_max_width_chars(48);
        activity.append(&activity_text);
        let lifecycle_text = label("", &["activity-text"]);
        lifecycle_text.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        lifecycle_text.set_max_width_chars(48);
        lifecycle_text.set_visible(false);
        activity.append(&lifecycle_text);
        activity.set_visible(false);
        root.append(&activity);
        let usage_slot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        usage_slot.set_valign(gtk4::Align::Center);
        root.append(&usage_slot);
        let subagent_slot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        subagent_slot.set_valign(gtk4::Align::Center);
        root.append(&subagent_slot);

        let gauge = gtk4::MenuButton::new();
        gauge.add_css_class("flat");
        gauge.add_css_class("gauge");
        let gauge_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let level = gtk4::LevelBar::new();
        level.set_min_value(0.0);
        level.set_max_value(1.0);
        level.set_width_request(96);
        level.set_valign(gtk4::Align::Center);
        level.add_css_class("context-level");
        let gauge_label = label("", &["gauge-text"]);
        gauge_box.append(&level);
        gauge_box.append(&gauge_label);
        gauge.set_child(Some(&gauge_box));
        gauge.update_property(&[gtk4::accessible::Property::Label("Context window")]);
        let gauge_pop = GaugePopover::new();
        gauge.set_popover(Some(&gauge_pop.popover));
        gauge.set_visible(false);
        // In a slot of its own: `set_gauge` shows and hides the gauge itself.
        let gauge_slot = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        gauge_slot.set_valign(gtk4::Align::Center);
        gauge_slot.append(&gauge);
        root.append(&gauge_slot);

        let bin = adw::BreakpointBin::new();
        bin.set_child(Some(&root));
        // With breakpoints, the bin's size request is its minimum, in both directions. The
        // width is fixed; the height follows the strip, whose items change (the usage meter is
        // two lines once it has data): see `fit_height`.
        bin.set_width_request(MIN_WIDTH);
        let steady_height = Rc::new(Cell::new(0));
        // A breakpoint can bring an item back that is taller than what was measured. Not from
        // inside the allocation that switched it.
        bin.connect_current_breakpoint_notify({
            let (bin, root, pending_mode) =
                (bin.downgrade(), root.downgrade(), pending_mode.downgrade());
            let steady_height = steady_height.clone();
            move |_| {
                let (bin, root, pending_mode) = (bin.clone(), root.clone(), pending_mode.clone());
                let steady_height = steady_height.clone();
                gtk4::glib::idle_add_local_once(move || {
                    if let (Some(bin), Some(root), Some(pending_mode)) =
                        (bin.upgrade(), root.upgrade(), pending_mode.upgrade())
                    {
                        fit_height(&bin, &root, &pending_mode, &steady_height);
                    }
                });
            }
        });
        let breakpoint = |below: f64| {
            let b = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
                adw::BreakpointConditionLengthType::MaxWidth,
                below,
                adw::LengthUnit::Sp,
            ));
            bin.add_breakpoint(b.clone());
            b
        };
        let hidden = false.to_value();
        // Added widest first: where several match, the last added (the narrowest) applies, so
        // each repeats the ones before it.
        // The activity's words go before the usage meter: the spinner and its tooltip still say
        // what the thread is doing, and the meter is the one thing here with no stand-in.
        let words_off = breakpoint(HIDE_ACTIVITY_WORDS_BELOW);
        words_off.add_setter(&activity_text, "visible", Some(&hidden));
        let gauge_off = breakpoint(HIDE_GAUGE_BELOW);
        for slot in [
            usage_slot.upcast_ref::<gtk4::Widget>(),
            gauge_slot.upcast_ref(),
            activity_text.upcast_ref(),
        ] {
            gauge_off.add_setter(slot, "visible", Some(&hidden));
        }
        let compact = breakpoint(COMPACT_BELOW);
        for slot in [
            usage_slot.upcast_ref::<gtk4::Widget>(),
            gauge_slot.upcast_ref(),
            subagent_slot.upcast_ref(),
            model.upcast_ref(),
            agent.upcast_ref(),
            // The spinner stays; the words are in the activity's tooltip and the shelf.
            activity_text.upcast_ref(),
            // The shield stays, with the list in its menu and its accessible name.
            access_text.upcast_ref(),
        ] {
            compact.add_setter(slot, "visible", Some(&hidden));
        }
        compact.add_setter(&root, "spacing", Some(&6.to_value()));
        // A class, not a `css-classes` setter: that would replace GTK's own (`horizontal`).
        compact.connect_apply({
            let root = root.downgrade();
            let mode = mode.downgrade();
            let guard = mode_guard.clone();
            move |_| {
                if let Some(root) = root.upgrade() {
                    root.add_css_class("compact");
                }
                if let Some(mode) = mode.upgrade() {
                    set_mode_names(&mode, &guard, &SHORT_NAMES);
                }
            }
        });
        compact.connect_unapply({
            let root = root.downgrade();
            let mode = mode.downgrade();
            let guard = mode_guard.clone();
            move |_| {
                if let Some(root) = root.upgrade() {
                    root.remove_css_class("compact");
                }
                if let Some(mode) = mode.upgrade() {
                    let names: Vec<_> = MODES.iter().map(|m| m.label()).collect();
                    set_mode_names(&mode, &guard, &names);
                }
            }
        });

        fit_height(&bin, &root, &pending_mode, &steady_height);
        Self {
            bin,
            root,
            chip,
            brand,
            agent,
            model,
            mode,
            pending_mode,
            mode_guard,
            breakpoints: [words_off, gauge_off, compact],
            access,
            access_list,
            shown_access: RefCell::new(Vec::new()),
            activity,
            usage_slot,
            subagent_slot,
            view_slot,
            activity_text,
            lifecycle_text,
            spinner,
            shown: RefCell::new(Activity::Idle),
            gauge,
            level,
            gauge_label,
            gauge_pop,
            warning: Cell::new(ContextWarning::default()),
            last_driver: Cell::new(None),
            steady_height,
        }
    }

    /// Puts the plan-usage indicator after the activity (dropped first as the strip narrows).
    pub fn set_usage(&self, widget: &impl IsA<gtk4::Widget>) {
        while let Some(old) = self.usage_slot.first_child() {
            self.usage_slot.remove(&old);
        }
        self.usage_slot.append(widget);
        self.fit_height();
    }

    /// Puts the thread's view switch after the mode picker.
    pub fn set_view_switch(&self, widget: &impl IsA<gtk4::Widget>) {
        self.view_slot.append(widget);
        self.fit_height();
    }

    /// Whether the strip has dropped its gauge (or more): too narrow for words that can be
    /// icons.
    pub fn is_narrow(&self) -> bool {
        let current = self.bin.current_breakpoint();
        self.breakpoints[1..]
            .iter()
            .any(|b| current.as_ref() == Some(b))
    }

    /// Calls `f` with whether the strip is narrow ([`Self::is_narrow`]): now, and whenever that
    /// changes.
    pub fn connect_narrow(&self, f: impl Fn(bool) + 'static) {
        let f = Rc::new(f);
        f(self.is_narrow());
        let bin = self.bin.downgrade();
        let narrow: Vec<adw::Breakpoint> = self.breakpoints[1..].to_vec();
        self.bin.connect_current_breakpoint_notify(move |_| {
            let Some(bin) = bin.upgrade() else { return };
            let current = bin.current_breakpoint();
            f(narrow.iter().any(|b| current.as_ref() == Some(b)));
        });
    }

    /// Puts the sub-agents button before the context gauge.
    pub fn set_subagents(&self, widget: &impl IsA<gtk4::Widget>) {
        self.subagent_slot.append(widget);
        self.fit_height();
    }

    /// The chip: the agent (and the model server it runs on, `server`), its model and effort.
    pub fn set_agent(
        &self,
        driver: Driver,
        server: Option<&str>,
        model: Option<&str>,
        pending: Option<&str>,
        effort: Option<&str>,
    ) {
        if let Some(prev) = self.last_driver.get() {
            self.chip.remove_css_class(accent_class(prev));
        }
        self.chip.add_css_class(accent_class(driver));
        self.last_driver.set(Some(driver));
        self.brand
            .set_from_gicon(&crate::icons::driver_icon(driver));
        let agent = match server {
            Some(server) => format!("{} · {server}", driver.info().label),
            None => driver.info().label.to_owned(),
        };
        self.agent.set_text(&agent);
        let mut model_text = match pending {
            Some(target) => match model {
                Some(previous) => format!("{previous} → {target} (pending)"),
                None => format!("{target} (pending)"),
            },
            None => match model {
                Some(m) => m.to_owned(),
                None => crate::config::agent_settings_model(driver, None)
                    .unwrap_or_else(|| "default model".to_owned()),
            },
        };
        if let Some(effort) = chip_effort(&model_text, effort) {
            model_text.push_str(" · ");
            model_text.push_str(effort);
        }
        self.model.set_text(&model_text);
        // The class starts the chip's pulse; adding it again while pending does not restart it.
        if pending.is_some() {
            self.chip.add_css_class("pending");
        } else {
            self.chip.remove_css_class("pending");
        }
        let name = format!("{agent} · {model_text}");
        self.chip
            .update_property(&[gtk4::accessible::Property::Label(&name)]);
        self.chip.set_tooltip_text(Some(&format!(
            "{name} · Switch model or agent in this thread; stops the current turn (/model)"
        )));
        self.fit_height();
    }

    pub fn set_mode(&self, mode: Mode) {
        self.mode_guard.set(true);
        self.mode.set_selected(mode_index(mode));
        self.mode_guard.set(false);
        if mode == Mode::Bypass {
            self.mode.add_css_class("mode-danger");
        } else {
            self.mode.remove_css_class("mode-danger");
        }
        self.mode
            .update_property(&[gtk4::accessible::Property::Label(&format!(
                "Interaction mode: {}",
                mode.label()
            ))]);
    }

    /// Locks the mode picker on dangerous permissive mode while the agent runs in it because
    /// nothing can gate it (`reason`), and unlocks it on `None`; the caller then shows the user's
    /// own mode again with [`Self::set_mode`].
    pub fn set_forced(&self, reason: Option<&str>) {
        match reason {
            Some(reason) => {
                self.mode_guard.set(true);
                self.mode.set_selected(mode_index(Mode::Bypass));
                self.mode_guard.set(false);
                self.mode.add_css_class("mode-danger");
                self.mode.set_sensitive(false);
                let text = format!("Dangerous permissive (forced): {reason}");
                self.mode.set_tooltip_text(Some(&text));
                self.mode
                    .update_property(&[gtk4::accessible::Property::Label(&format!(
                        "Interaction mode: {text}"
                    ))]);
            }
            None => self.mode.set_sensitive(true),
        }
    }

    pub fn set_text_scale(&self, scale: f64) {
        for (breakpoint, width) in self.breakpoints.iter().zip([
            HIDE_ACTIVITY_WORDS_BELOW,
            HIDE_GAUGE_BELOW,
            COMPACT_BELOW,
        ]) {
            breakpoint.set_condition(Some(&adw::BreakpointCondition::new_length(
                adw::BreakpointConditionLengthType::MaxWidth,
                width * scale,
                adw::LengthUnit::Sp,
            )));
        }
        self.steady_height.set(0);
        self.fit_height();
    }

    pub fn set_pending_mode(&self, pending: Option<Mode>) {
        let hint = pending.map(|mode| format!("Next turn: {}", mode.label()));
        let effective = MODES
            .get(self.mode.selected() as usize)
            .copied()
            .unwrap_or(Mode::Ask);
        let effective_hint = format!("{} (/mode)", effective.label());
        self.pending_mode.set_text(hint.as_deref().unwrap_or(""));
        self.pending_mode.set_visible(pending.is_some());
        // The class starts its pulse, so it comes and goes with the hint.
        if pending.is_some() {
            self.pending_mode.add_css_class("pending-mode");
        } else {
            self.pending_mode.remove_css_class("pending-mode");
        }
        self.mode
            .set_tooltip_text(hint.as_deref().or(Some(&effective_hint)));
        self.mode
            .update_property(&[gtk4::accessible::Property::Description(
                hint.as_deref().unwrap_or("Effective interaction mode"),
            )]);
        self.fit_height();
    }

    /// Shows the "Extra access" chip while `grants` (one line each) is not empty, and lists
    /// them in its tooltip and menu. Cheap to call on every change.
    pub fn set_extra_access(&self, grants: &[String]) {
        if *self.shown_access.borrow() == grants {
            return;
        }
        *self.shown_access.borrow_mut() = grants.to_vec();
        let list = grants.join("\n");
        self.access_list.set_text(&list);
        self.access.set_visible(!grants.is_empty());
        let tip = format!("Allowed for this Codex session:\n{list}");
        self.access.set_tooltip_text(Some(&tip));
        // A short name, and the list (which may be long) as its description.
        self.access.update_property(&[
            gtk4::accessible::Property::Label("Extra access for this Codex session"),
            gtk4::accessible::Property::Description(&grants.join(", ")),
        ]);
        self.fit_height();
    }

    /// The chip's list while it shows, else `None` (tests).
    #[cfg(test)]
    pub fn extra_access_shown(&self) -> Option<(String, String)> {
        self.access.is_visible().then(|| {
            (
                self.access_list.text().to_string(),
                self.access.tooltip_text().unwrap_or_default().to_string(),
            )
        })
    }

    /// Shows what the thread is doing: its agent starting, resuming or paused, the main agent
    /// working, only background work left (its spinner in the background colour), finished, or
    /// nothing.
    pub fn set_activity(&self, activity: &Activity) {
        if *self.shown.borrow() == *activity {
            return;
        }
        let text = activity.text();
        self.activity.set_visible(text.is_some());
        let text = text.unwrap_or_default();
        let lifecycle = matches!(
            activity,
            Activity::Starting | Activity::Resuming | Activity::Paused
        );
        self.lifecycle_text.set_visible(lifecycle);
        self.lifecycle_text
            .set_text(if lifecycle { &text } else { "" });
        self.activity_text
            .set_text(if lifecycle { "" } else { &text });
        self.activity
            .set_tooltip_text((!text.is_empty()).then_some(text.as_str()));
        let busy = activity.busy();
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
        let waiting = matches!(
            activity,
            Activity::Waiting { .. } | Activity::WaitingForWorkers { .. }
        );
        let finished = matches!(
            activity,
            Activity::Finished | Activity::Failed | Activity::Stopped
        );
        for (class, on) in [
            ("activity-background", waiting),
            ("activity-finished", finished),
            ("activity-paused", *activity == Activity::Paused),
        ] {
            if on {
                self.activity.add_css_class(class);
            } else {
                self.activity.remove_css_class(class);
            }
        }
        *self.shown.borrow_mut() = activity.clone();
        self.fit_height();
    }

    /// Whether the header says the main agent is working (tests).
    #[cfg(test)]
    pub fn running_shown(&self) -> bool {
        matches!(*self.shown.borrow(), Activity::Working { .. }) && self.activity.is_visible()
    }

    /// Whether the activity's words (not just its spinner) are showing (tests).
    #[cfg(test)]
    pub fn activity_words_shown(&self) -> bool {
        self.activity.is_visible()
            && ((!self.activity_text.text().is_empty() && self.activity_text.is_visible())
                || self.lifecycle_text.is_visible())
    }

    /// The right edge of the last visible item of the strip, and the width the strip has, in px
    /// (tests): the item is clipped by the window when the first exceeds the second.
    #[cfg(test)]
    pub fn right_edge(&self) -> (f32, f32) {
        let mut edge = 0f32;
        let mut child = self.root.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            if c.is_visible() && c.width() > 0 {
                if let Some(b) = c.compute_bounds(&self.root) {
                    edge = edge.max(b.x() + b.width());
                }
            }
        }
        (edge, self.bin.width() as f32)
    }

    /// The status text the header shows, if any (tests).
    #[cfg(test)]
    pub fn activity_shown(&self) -> Option<String> {
        self.activity.is_visible().then(|| {
            if self.lifecycle_text.is_visible() {
                self.lifecycle_text.text().to_string()
            } else {
                self.activity_text.text().to_string()
            }
        })
    }

    pub fn set_gauge(&self, gauge: Option<&Gauge>) {
        self.show_gauge(gauge);
        self.fit_height();
    }

    /// Sets the popover's rows from what the agent can do now.
    pub fn set_meter_actions(
        &self,
        compact_command: Option<&str>,
        agent: &str,
        running: bool,
        has_breakdown: bool,
    ) {
        self.gauge_pop.set_actions(&meter_actions(
            compact_command,
            agent,
            running,
            has_breakdown,
        ));
    }

    /// Called with the popover action the user picked (the popover is already closed).
    pub fn connect_meter_action(&self, f: impl Fn(MeterAction) + 'static) {
        *self.gauge_pop.handler.borrow_mut() = Some(Rc::new(f));
    }

    /// The warning threshold the bar turns amber at (Settings → General → Threads); the gauge
    /// is drawn again against it.
    pub fn set_warning(&self, warning: ContextWarning, gauge: Option<&Gauge>) {
        self.warning.set(warning);
        self.set_gauge(gauge);
    }

    fn show_gauge(&self, gauge: Option<&Gauge>) {
        let Some(g) = gauge else {
            self.gauge.set_visible(false);
            return;
        };
        self.gauge.set_visible(true);
        let meter = g.meter().with_warning(self.warning.get());
        self.gauge_label.set_text(&meter.text());
        if meter.state() == ContextState::Unknown {
            self.gauge_label.add_css_class("gauge-unknown");
        } else {
            self.gauge_label.remove_css_class("gauge-unknown");
        }
        match meter.bar() {
            Some((fill, _)) => {
                self.level.set_visible(true);
                self.level.set_value(fill);
                // Past the warning point the bar turns amber; at 90% it turns red.
                self.level
                    .remove_offset_value(Some(gtk4::LEVEL_BAR_OFFSET_LOW));
                self.level
                    .remove_offset_value(Some(gtk4::LEVEL_BAR_OFFSET_HIGH));
                self.level
                    .remove_offset_value(Some(gtk4::LEVEL_BAR_OFFSET_FULL));
                self.level.add_offset_value("ok", meter.warn_at());
                self.level.add_offset_value("warn", Level::HOT_AT);
                self.level.add_offset_value("hot", 1.0);
            }
            None => self.level.set_visible(false),
        }
        self.gauge.set_tooltip_text(Some(&meter.tooltip()));
        self.gauge
            .update_property(&[gtk4::accessible::Property::Label(&format!(
                "Context window: {}",
                meter.summary()
            ))]);
        self.gauge_pop.show(&meter);
    }

    /// The gauge button's text as drawn (tests).
    #[cfg(test)]
    pub(super) fn gauge_text_shown(&self) -> String {
        self.gauge_label.text().to_string()
    }

    /// The bar's warning point as drawn (tests).
    #[cfg(test)]
    pub(super) fn level_warn_offset(&self) -> Option<f64> {
        self.level.offset_value(Some("ok"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_array_is_complete_and_indexed_both_ways() {
        // Exhaustive: adding a Mode fails to compile until MODES and mode_index are updated.
        for m in [Mode::Ask, Mode::AcceptEdits, Mode::Plan, Mode::Bypass] {
            match m {
                Mode::Ask | Mode::AcceptEdits | Mode::Plan | Mode::Bypass => {}
            }
            assert_eq!(MODES[mode_index(m) as usize], m);
        }
        assert_eq!(MODES.len(), 4);
        assert_eq!(SHORT_NAMES.len(), MODES.len());
        // The divider sets the dangerous mode apart from the others: it must stay last.
        assert_eq!(MODES.last(), Some(&Mode::Bypass));
    }

    #[test]
    fn the_chip_names_an_effort_once() {
        assert_eq!(chip_effort("opus", Some("high")), Some("high"));
        assert_eq!(
            chip_effort("opus → sonnet (pending)", Some("low")),
            Some("low")
        );
        // agy's id already carries it.
        assert_eq!(chip_effort("gemini-3-pro-high", Some("high")), None);
        assert_eq!(
            chip_effort("gemini-3-pro-high (pending)", Some("high")),
            None
        );
        assert_eq!(chip_effort("opus", None), None);
        assert_eq!(chip_effort("opus", Some("")), None);
    }

    #[test]
    fn gauge_maths() {
        let g = Gauge {
            used: 50_000,
            max: Some(200_000),
            auto_compact_at: Some(160_000),
            estimated: false,
        };
        assert_eq!(gauge_fraction(&g), Some((0.25, Some(0.8))));
        assert_eq!(gauge_text(&g), "75% left");
        assert_eq!(gauge_used_text(&g), "50k / 200k");
        let unknown = Gauge {
            used: 1_234,
            max: None,
            auto_compact_at: None,
            estimated: false,
        };
        assert_eq!(gauge_fraction(&unknown), None);
        assert_eq!(gauge_text(&unknown), "context ?");
        assert_eq!(gauge_used_text(&unknown), "1.2k tokens");
        // A zero window is as unknown as a missing one: no bar, never a full or empty one.
        let zero = Gauge {
            max: Some(0),
            ..unknown
        };
        assert_eq!(gauge_fraction(&zero), None);
        assert_eq!(gauge_text(&zero), "context ?");
        assert_eq!(
            gauge_tooltip(&unknown),
            "This agent has not reported its context window size. 1.2k tokens used so far."
        );
        assert_eq!(
            gauge_tooltip(&g),
            "Context window: 50k / 200k used, 150k left. Auto-compacts at 160k."
        );
        let no_compact = Gauge {
            auto_compact_at: None,
            ..g
        };
        assert_eq!(
            gauge_tooltip(&no_compact),
            "Context window: 50k / 200k used, 150k left."
        );
        let over = Gauge {
            used: 300,
            max: Some(200),
            ..unknown
        };
        assert_eq!(gauge_fraction(&over), Some((1.0, None)));
        // Codex's "no figure": used 0 and no window reads as unknown, not as an empty window.
        let codex_blank = Gauge { used: 0, ..unknown };
        assert_eq!(gauge_fraction(&codex_blank), None);
        assert_eq!(gauge_text(&codex_blank), "context ?");
        assert_eq!(
            gauge_tooltip(&codex_blank),
            "This agent has not reported its context window size."
        );
    }

    #[test]
    fn gauge_bar_follows_state_and_popover_rows_wait_for_the_turn() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        super::super::load_style();
        let header = Header::new();
        let known = Gauge {
            used: 50_000,
            max: Some(200_000),
            auto_compact_at: None,
            estimated: false,
        };
        header.set_gauge(Some(&known));
        assert!(header.gauge.is_visible() && header.level.is_visible());
        // The threshold setting moves the bar's warning point as it is made.
        assert_eq!(header.level_warn_offset(), Some(0.75));
        header.set_warning(ContextWarning::At60, Some(&known));
        assert_eq!(header.level_warn_offset(), Some(0.6));
        header.set_warning(ContextWarning::Off, Some(&known));
        assert_eq!(header.level_warn_offset(), Some(0.75));
        // The Local agent's estimate says so on the button and in the popover.
        let local = Gauge {
            used: 8_192,
            max: Some(32_768),
            auto_compact_at: None,
            estimated: true,
        };
        header.set_gauge(Some(&local));
        assert_eq!(header.gauge_label.text(), "~75% left");
        assert_eq!(header.gauge_pop.summary.text(), "~75% left (estimate)");
        assert!(header
            .gauge
            .tooltip_text()
            .is_some_and(|t| t.starts_with("Context budget: ") && t.contains("An estimate")));
        let unknown = Gauge {
            used: 0,
            max: None,
            auto_compact_at: None,
            estimated: false,
        };
        header.set_gauge(Some(&unknown));
        assert!(header.gauge.is_visible());
        assert!(!header.level.is_visible());
        assert_eq!(header.gauge_label.text(), "context ?");
        // agy: tokens used, no window, so no bar and no percentage.
        let agy = Gauge {
            used: 120_000,
            ..unknown
        };
        header.set_gauge(Some(&agy));
        assert!(!header.level.is_visible());
        assert_eq!(header.gauge_label.text(), "context ?");
        assert!(header
            .gauge
            .tooltip_text()
            .is_some_and(|t| t.contains("120k tokens used so far")));

        header.set_meter_actions(Some("/compact"), "Claude", true, true);
        for (action, button, reason) in &header.gauge_pop.rows {
            match action {
                MeterAction::Breakdown => {
                    assert!(
                        button.property::<bool>("sensitive") && !reason.property::<bool>("visible")
                    );
                }
                _ => {
                    assert!(button.property::<bool>("visible"), "{action:?} visible");
                    assert!(
                        !button.property::<bool>("sensitive"),
                        "{action:?} sensitive"
                    );
                    assert!(reason.property::<bool>("visible"));
                    assert_eq!(reason.text(), "Wait for the current turn to finish.");
                }
            }
        }
        header.set_meter_actions(Some("/compact"), "Claude", false, true);
        assert!(header
            .gauge_pop
            .rows
            .iter()
            .all(|(_, b, r)| b.property::<bool>("sensitive") && !r.property::<bool>("visible")));
        // No native command: Compact is not offered at all.
        header.set_meter_actions(None, "Local", false, false);
        let compact = &header.gauge_pop.rows[0];
        assert_eq!(compact.0, MeterAction::Compact);
        assert!(!compact.1.property::<bool>("visible"));
    }

    #[test]
    fn chip_is_centred_single_line_and_transient_height_recovers() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        super::super::load_style();

        let header = Header::new();
        assert_eq!(header.chip.valign(), gtk4::Align::Center);
        assert!(header.agent.is_single_line_mode());
        assert!(header.model.is_single_line_mode());

        header.set_agent(
            Driver::Claude,
            None,
            Some("claude-opus-4-6"),
            None,
            Some("high"),
        );
        let single_line_chip_h = header.chip.measure(gtk4::Orientation::Vertical, -1).0;
        let steady_req = header.bin.height_request();
        assert!(steady_req > 0);

        // Newlines in a user-configured server name or model ID must never make the chip taller.
        header.set_agent(
            Driver::Local,
            Some("Ollama\nRTX 4080"),
            Some("qwen2.5-coder\n14b"),
            None,
            None,
        );
        assert_eq!(
            header.chip.measure(gtk4::Orientation::Vertical, -1).0,
            single_line_chip_h
        );

        // A deferred mode switch grows the header strip temporarily while shown, then releases
        // that extra height once cleared instead of latching it permanently.
        header.set_pending_mode(Some(Mode::Bypass));
        assert!(header.bin.height_request() > steady_req);
        header.set_pending_mode(None);
        assert_eq!(header.bin.height_request(), steady_req);
    }
}
