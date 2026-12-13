//! Test helpers for code that runs on the glib main loop. No display, no real HOME or XDG.

use std::time::{Duration, Instant};

use gtk4::glib;

/// Capture only a synthetic test window when the QA runner requests artefacts.
pub fn capture_window(window: &gtk4::Window, name: &str) {
    use gtk4::prelude::*;
    let Some(directory) = std::env::var_os("AGENT_TERMINAL_QA_ARTIFACTS") else {
        return;
    };
    let capture = || -> Result<(), String> {
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("invalid synthetic screenshot name".into());
        }
        let paintable = gtk4::WidgetPaintable::new(Some(window));
        let snapshot = gtk4::Snapshot::new();
        paintable.snapshot(&snapshot, window.width() as f64, window.height() as f64);
        let node = snapshot.to_node().ok_or("window snapshot unavailable")?;
        let renderer = window.renderer().ok_or("window renderer unavailable")?;
        let texture = renderer.render_texture(&node, None);
        let directory = std::path::PathBuf::from(&directory);
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        texture
            .save_to_png(directory.join(format!("{name}.png")))
            .map_err(|error| error.to_string())
    };
    // Artefacts aid diagnosis; capture errors must not replace the geometry assertion.
    if let Err(error) = capture() {
        eprintln!("Synthetic screenshot {name} unavailable: {error}");
    }
}

/// A session that runs `program` with `extra_args` in `cwd`, in Ask mode, with no model, effort,
/// resume, hook or delegation: the base every session test changes what it needs on.
pub fn open_session(
    program: impl Into<String>,
    extra_args: Vec<String>,
    cwd: impl Into<String>,
) -> agent_core::adapter::OpenSession {
    agent_core::adapter::OpenSession {
        program: program.into(),
        extra_args,
        cwd: cwd.into(),
        model: None,
        effort: None,
        mode: agent_core::adapter::Mode::Ask,
        resume: None,
        new_session_id: None,
        approval_hook: false,
        forced_permissive: false,
        delegation: None,
    }
}

/// Runs `body` with a private main context as the thread default, so every test drives its own
/// loop and tests running in parallel threads never share a context.
pub fn in_loop<R>(body: impl FnOnce(&glib::MainContext) -> R) -> R {
    let ctx = glib::MainContext::new();
    ctx.with_thread_default(|| body(&ctx))
        .expect("acquire the test main context")
}

/// Iterates `ctx` until `cond` holds. Returns false on timeout (`secs`).
pub fn pump_until(ctx: &glib::MainContext, secs: u64, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        if Instant::now() > deadline {
            return false;
        }
        if !ctx.iteration(false) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    true
}

/// Iterates `ctx` until `dialog` is open as the user sees it, so a `close()` then does what
/// Escape or a press outside would: mapped, then two of its frames drawn. libadwaita 1.5 opens a
/// dialog's sheet on the second frame after it is mapped, and a `close()` before that does
/// nothing at all (no `closed`, no response, and the sheet still opens); later versions open it
/// at once. Bounded by the dialog's own frame clock, with `secs` as the timeout (false).
pub fn pump_until_dialog_open(ctx: &glib::MainContext, dialog: &adw::Dialog, secs: u64) -> bool {
    use gtk4::prelude::*;
    use std::{cell::Cell, rc::Rc};
    if !pump_until(ctx, secs, || dialog.is_mapped()) {
        return false;
    }
    // Added after the dialog's own (it adds one when mapped), and every frame runs them all, so
    // this one's second frame is at least the dialog's second.
    let frames = Rc::new(Cell::new(0u32));
    let seen = Rc::clone(&frames);
    let tick = dialog.add_tick_callback(move |_, _| {
        seen.set(seen.get() + 1);
        glib::ControlFlow::Continue
    });
    let open = pump_until(ctx, secs, || frames.get() >= 2);
    tick.remove();
    open
}

/// The kept warnings: `Some` while a [`GtkWarningCapture`] is alive, `None` otherwise. The flag
/// and the buffer are one value under one lock, so checking and appending cannot interleave
/// with a guard starting, draining or dropping.
static GTK_WARNINGS: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);

/// Keeps GTK, Adwaita and GDK warnings and criticals (the layout ones: "Trying to measure ...
/// for width of 0", "... exceeds ... width", "attempt to allocate ... width -N") while it lives.
/// Only the domain and message text are kept. GLib lets a log writer be installed once, so the
/// first guard installs a permanent one that forwards every record to the default writer
/// unchanged and collects only while a guard is alive. Exclusive: the collection is
/// process-wide, so starting a guard while another is alive panics (a test bug).
pub struct GtkWarningCapture {
    /// Only [`Self::start`] makes one.
    _private: (),
}

impl GtkWarningCapture {
    pub fn start() -> Self {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            glib::log_set_writer_func(|level, fields| {
                if matches!(level, glib::LogLevel::Warning | glib::LogLevel::Critical) {
                    let field = |key: &str| {
                        fields
                            .iter()
                            .find(|f| f.key() == key)
                            .and_then(|f| f.value_str())
                            .unwrap_or("")
                    };
                    let domain = field("GLIB_DOMAIN");
                    if matches!(domain, "Gtk" | "Adwaita" | "Gdk") {
                        let message = format!("{domain}: {}", field("MESSAGE"));
                        let mut kept = GTK_WARNINGS
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(all) = kept.as_mut() {
                            all.push(message);
                        }
                    }
                }
                glib::log_writer_default(level, fields)
            });
        });
        let mut kept = GTK_WARNINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            kept.is_none(),
            "a GtkWarningCapture is already alive: captures do not nest"
        );
        *kept = Some(Vec::new());
        Self { _private: () }
    }

    /// The warnings kept since the guard started or this was last called.
    pub fn take(&self) -> Vec<String> {
        let mut kept = GTK_WARNINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        kept.as_mut().map(std::mem::take).unwrap_or_default()
    }
}

impl Drop for GtkWarningCapture {
    fn drop(&mut self) {
        *GTK_WARNINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// A widget's minimum size along `orientation` (unconstrained in the other).
pub fn min_size(widget: &gtk4::Widget, orientation: gtk4::Orientation) -> i32 {
    use gtk4::prelude::*;
    widget.measure(orientation, -1).0
}

/// Every mapped `AdwBreakpointBin` under `root` whose child needs more room than the bin was
/// given. A bin with breakpoints reports only its size request as its minimum, so its overflow
/// never shows in `root`'s: each must be checked at its own allocation. Also check clamp widths,
/// since scroll containers can conceal an unbounded row's horizontal minimum.
pub fn overflowing_bins(root: &gtk4::Widget) -> Vec<String> {
    use gtk4::prelude::*;
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(widget) = stack.pop() {
        if !widget.is_mapped() {
            continue;
        }
        if widget.is::<gtk4::Button>() && widget.has_css_class("pill") {
            let mut parent = widget.parent();
            let mut interruption = false;
            while let Some(ancestor) = parent {
                interruption |= ancestor.has_css_class("interruption-shelf");
                parent = ancestor.parent();
            }
            if interruption {
                if let Some(bounds) = widget.compute_bounds(&widget) {
                    // 34 px: the minimum height for primary actions.
                    if bounds.width() < 34.0 || bounds.height() < 34.0 {
                        out.push(format!(
                            "permission target is {}×{}; needs 34×34",
                            bounds.width(),
                            bounds.height()
                        ));
                    }
                }
            }
        }
        if let Some(bin) = widget.downcast_ref::<adw::BreakpointBin>() {
            if let Some(child) = adw::prelude::BreakpointBinExt::child(bin) {
                let (w, h) = (bin.width(), bin.height());
                let (cw, ch) = (
                    min_size(&child, gtk4::Orientation::Horizontal),
                    min_size(&child, gtk4::Orientation::Vertical),
                );
                if cw > w || ch > h {
                    out.push(format!(
                        "{} {}×{} holds a child needing {cw}×{ch}",
                        child.css_classes().join("."),
                        w,
                        h
                    ));
                }
            }
        }
        if let Some(clamp) = widget.downcast_ref::<adw::Clamp>() {
            if let Some(child) = clamp.child() {
                let needed = min_size(&child, gtk4::Orientation::Horizontal);
                if needed > clamp.width() {
                    out.push(format!(
                        "clamp {} px holds a child needing {needed} px\n{}",
                        clamp.width(),
                        min_size_report(&child, gtk4::Orientation::Horizontal, 100)
                    ));
                }
            }
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            stack.push(c);
        }
    }
    out
}

/// Why `root` needs at least `limit` px along `orientation`: every laid-out descendant that
/// alone needs `threshold` px or more, indented by depth, with its type, CSS classes and any
/// label text. A widget whose minimum is too big shows up with the children that make it so.
pub fn min_size_report(
    root: &gtk4::Widget,
    orientation: gtk4::Orientation,
    threshold: i32,
) -> String {
    use gtk4::prelude::*;
    fn describe(widget: &gtk4::Widget) -> String {
        let classes = widget.css_classes().join(".");
        let text = widget
            .downcast_ref::<gtk4::Label>()
            .map(|l| {
                let t: String = l.text().chars().take(40).collect();
                format!(" {t:?}")
            })
            .unwrap_or_default();
        format!(
            "{}{}{text}",
            widget.type_().name(),
            if classes.is_empty() {
                String::new()
            } else {
                format!(".{classes}")
            }
        )
    }
    fn walk(
        widget: &gtk4::Widget,
        orientation: gtk4::Orientation,
        threshold: i32,
        depth: usize,
        out: &mut String,
    ) {
        let min = min_size(widget, orientation);
        out.push_str(&format!(
            "{:indent$}{min:>5} {}\n",
            "",
            describe(widget),
            indent = depth * 2
        ));
        let mut child = widget.first_child();
        while let Some(c) = child {
            if c.should_layout() && min_size(&c, orientation) >= threshold {
                walk(&c, orientation, threshold, depth + 1, out);
            }
            child = c.next_sibling();
        }
    }
    let mut out = String::new();
    walk(root, orientation, threshold, 0, &mut out);
    out
}

/// `root` and every widget below it.
pub fn descendants(root: &gtk4::Widget) -> Vec<gtk4::Widget> {
    use gtk4::prelude::*;
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(widget) = stack.pop() {
        let mut child = widget.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            stack.push(c);
        }
        out.push(widget);
    }
    out
}

/// The first widget of type `T` at or below `root`, in document order (a widget before its
/// children, children in order).
pub fn find_first<T: gtk4::prelude::IsA<gtk4::Widget>>(root: &gtk4::Widget) -> Option<T> {
    find_where(root, &|_| true)
}

/// The first widget of type `T` with CSS class `class` at or below `root`, in document order.
pub fn find_by_class<T: gtk4::prelude::IsA<gtk4::Widget>>(
    root: &gtk4::Widget,
    class: &str,
) -> Option<T> {
    use gtk4::prelude::*;
    find_where(root, &|w: &gtk4::Widget| w.has_css_class(class))
}

/// Every widget of type `T` at or below `root`, in document order.
pub fn find_all<T: gtk4::prelude::IsA<gtk4::Widget>>(root: &gtk4::Widget) -> Vec<T> {
    let mut out = Vec::new();
    collect_where(root, &|_| true, &mut out);
    out
}

/// Every widget of type `T` with CSS class `class` at or below `root`, in document order.
pub fn find_all_by_class<T: gtk4::prelude::IsA<gtk4::Widget>>(
    root: &gtk4::Widget,
    class: &str,
) -> Vec<T> {
    use gtk4::prelude::*;
    let mut out = Vec::new();
    collect_where(root, &|w: &gtk4::Widget| w.has_css_class(class), &mut out);
    out
}

fn collect_where<T: gtk4::prelude::IsA<gtk4::Widget>>(
    widget: &gtk4::Widget,
    keep: &dyn Fn(&gtk4::Widget) -> bool,
    out: &mut Vec<T>,
) {
    use gtk4::prelude::*;
    if keep(widget) {
        if let Some(found) = widget.downcast_ref::<T>() {
            out.push(found.clone());
        }
    }
    let mut child = widget.first_child();
    while let Some(w) = child {
        collect_where(&w, keep, out);
        child = w.next_sibling();
    }
}

fn find_where<T: gtk4::prelude::IsA<gtk4::Widget>>(
    widget: &gtk4::Widget,
    keep: &dyn Fn(&gtk4::Widget) -> bool,
) -> Option<T> {
    use gtk4::prelude::*;
    if keep(widget) {
        if let Some(found) = widget.downcast_ref::<T>() {
            return Some(found.clone());
        }
    }
    let mut child = widget.first_child();
    while let Some(w) = child {
        if let Some(found) = find_where(&w, keep) {
            return Some(found);
        }
        child = w.next_sibling();
    }
    None
}

/// The text of every label at or below `root`.
pub fn label_texts(root: &gtk4::Widget) -> Vec<String> {
    use gtk4::prelude::*;
    descendants(root)
        .iter()
        .filter_map(|w| w.downcast_ref::<gtk4::Label>())
        .map(|l| l.text().to_string())
        .collect()
}

/// Whether `widget`'s accessible label is exactly `label`, as GTK's own test check reads it.
pub fn has_accessible_label(widget: &gtk4::Widget, label: &str) -> bool {
    use gtk4::glib::translate::ToGlibPtr;
    use gtk4::prelude::*;
    let Ok(label) = std::ffi::CString::new(label) else {
        return false;
    };
    let accessible = widget.upcast_ref::<gtk4::Accessible>();
    // SAFETY: `accessible` is a live GtkAccessible for the call, the property takes one
    // NUL-terminated string, and a non-NULL result is a newly allocated message we free.
    unsafe {
        let message = gtk4::ffi::gtk_test_accessible_check_property(
            accessible.to_glib_none().0,
            gtk4::ffi::GTK_ACCESSIBLE_PROPERTY_LABEL,
            label.as_ptr(),
        );
        if message.is_null() {
            true
        } else {
            gtk4::glib::ffi::g_free(message.cast());
            false
        }
    }
}

/// Whether `widget`'s accessible orientation is `orientation`, as GTK's own test check reads it.
pub fn has_accessible_orientation(widget: &gtk4::Widget, orientation: gtk4::Orientation) -> bool {
    use gtk4::glib::translate::{IntoGlib, ToGlibPtr};
    use gtk4::prelude::*;
    let accessible = widget.upcast_ref::<gtk4::Accessible>();
    // SAFETY: `accessible` is a live GtkAccessible for the call, the property takes one
    // GtkOrientation, and a non-NULL result is a newly allocated message we free.
    unsafe {
        let message = gtk4::ffi::gtk_test_accessible_check_property(
            accessible.to_glib_none().0,
            gtk4::ffi::GTK_ACCESSIBLE_PROPERTY_ORIENTATION,
            orientation.into_glib(),
        );
        if message.is_null() {
            true
        } else {
            gtk4::glib::ffi::g_free(message.cast());
            false
        }
    }
}

/// Whether `widget`'s accessible current value is `value`, as GTK's own test check reads it.
pub fn has_accessible_value_now(widget: &gtk4::Widget, value: f64) -> bool {
    use gtk4::glib::translate::ToGlibPtr;
    use gtk4::prelude::*;
    let accessible = widget.upcast_ref::<gtk4::Accessible>();
    // SAFETY: `accessible` is a live GtkAccessible for the call, the property takes one double,
    // and a non-NULL result is a newly allocated message we free.
    unsafe {
        let message = gtk4::ffi::gtk_test_accessible_check_property(
            accessible.to_glib_none().0,
            gtk4::ffi::GTK_ACCESSIBLE_PROPERTY_VALUE_NOW,
            value,
        );
        if message.is_null() {
            true
        } else {
            gtk4::glib::ffi::g_free(message.cast());
            false
        }
    }
}

/// Whether `widget`'s accessible busy state is `busy`, as GTK's own test check reads it.
pub fn has_accessible_busy(widget: &gtk4::Widget, busy: bool) -> bool {
    use gtk4::glib::translate::ToGlibPtr;
    use gtk4::prelude::*;
    let accessible = widget.upcast_ref::<gtk4::Accessible>();
    // SAFETY: `accessible` is a live GtkAccessible for the call, the busy state takes one
    // gboolean, and a non-NULL result is a newly allocated message we free.
    unsafe {
        let message = gtk4::ffi::gtk_test_accessible_check_state(
            accessible.to_glib_none().0,
            gtk4::ffi::GTK_ACCESSIBLE_STATE_BUSY,
            gtk4::glib::ffi::gboolean::from(busy),
        );
        if message.is_null() {
            true
        } else {
            gtk4::glib::ffi::g_free(message.cast());
            false
        }
    }
}

/// The marker `make` sets (`DISPLAY_ENV`) for a run on its private Xvfb display and D-Bus session.
pub const VIRTUAL_DISPLAY_MARKER: &str = "AGENT_TERMINAL_TEST_DISPLAY";

/// Panics unless the test runs on the private display the make targets provide. A GTK test opens
/// real windows, and a bare `cargo test` would put them on the developer's own desktop.
pub fn require_virtual_display() {
    assert!(
        std::env::var(VIRTUAL_DISPLAY_MARKER).as_deref() == Ok("xvfb"),
        "GTK tests open windows: run them through `make test` / `make test-one T=...`, which use \
         a private Xvfb display ({VIRTUAL_DISPLAY_MARKER}=xvfb is not set)"
    );
}

/// Whether a display test that cannot press real keys must fail rather than skip: on CI (the
/// `CI` variable set and not `false`/`0`/empty) a missing libXtst is a broken runner, and a
/// skip would let the keyboard path go untested unnoticed. A developer machine without
/// libXtst keeps the skip.
pub fn real_keys_required() -> bool {
    real_keys_required_for(std::env::var("CI").ok().as_deref())
}

fn real_keys_required_for(ci: Option<&str>) -> bool {
    ci.is_some_and(|v| !matches!(v.trim(), "" | "0") && !v.trim().eq_ignore_ascii_case("false"))
}

/// `gtk4::init()` for tests: the one way a test initialises GTK, behind
/// [`require_virtual_display`].
pub fn gtk_init() -> Result<(), glib::BoolError> {
    require_virtual_display();
    gtk4::init()
}

/// `adw::init()` for tests, behind [`require_virtual_display`] like [`gtk_init`].
pub fn adw_init() -> Result<(), glib::BoolError> {
    require_virtual_display();
    adw::init()
}

/// GTK, libadwaita, the bundled icons and the stylesheet, as the app sets them up: for the
/// native tests that present windows. Returns the default main context they run on.
pub fn native_init() -> glib::MainContext {
    gtk_init().expect("GTK must be available for the native gate");
    adw_init().expect("libadwaita init");
    crate::icons::register();
    crate::load_css();
    glib::MainContext::default()
}

/// Whether pressing `widget` does something by itself: a button, a list row or anything with a
/// click gesture of its own.
fn is_click_target(widget: &gtk4::Widget) -> bool {
    use gtk4::prelude::*;
    widget.is::<gtk4::Button>()
        || widget.is::<gtk4::MenuButton>()
        || widget.is::<gtk4::ListBoxRow>()
        || widget.is::<gtk4::Expander>()
        || widget.is::<gtk4::CheckButton>()
        || widget
            .observe_controllers()
            .into_iter()
            .flatten()
            .any(|c| c.is::<gtk4::GestureClick>())
}

/// Describes every selectable label under `root` that sits inside a button or click target. A
/// selectable label claims the press (it places a caret), so the target never fires.
pub fn selectable_labels_in_click_targets(root: &gtk4::Widget) -> Vec<String> {
    use gtk4::prelude::*;
    let mut out = Vec::new();
    for widget in descendants(root) {
        let Some(label) = widget.downcast_ref::<gtk4::Label>() else {
            continue;
        };
        if !label.is_selectable() {
            continue;
        }
        let mut parent = label.parent();
        while let Some(ancestor) = parent {
            if is_click_target(&ancestor) {
                out.push(format!(
                    "selectable label {:?} ({}) inside {} ({})",
                    label.text().chars().take(40).collect::<String>(),
                    label.css_classes().join("."),
                    ancestor.type_().name(),
                    ancestor.css_classes().join(".")
                ));
                break;
            }
            parent = ancestor.parent();
        }
    }
    out
}

/// The buttons the audits look at under `root`: every `Button`, `MenuButton` and `ToggleButton`
/// that is shown (popover contents count), leaving out a `MenuButton`'s or `SplitButton`'s own
/// inner buttons (the parent's business), hidden buttons (not targets) and the apply button of
/// an entry row that never shows one.
pub fn audited_buttons(root: &gtk4::Widget) -> Vec<gtk4::Widget> {
    use gtk4::prelude::*;
    descendants(root)
        .into_iter()
        .filter(|widget| {
            let button = widget.is::<gtk4::Button>()
                || widget.is::<gtk4::MenuButton>()
                || widget.is::<gtk4::ToggleButton>();
            let inner = widget
                .parent()
                .is_some_and(|p| p.is::<gtk4::MenuButton>() || p.is::<adw::SplitButton>());
            button && !inner && shown_or_in_popover(widget) && !unused_apply_button(widget)
        })
        .collect()
}

/// An entry row's apply button on a row that does not show one: it exists but never appears.
fn unused_apply_button(widget: &gtk4::Widget) -> bool {
    use gtk4::prelude::*;
    if !crate::a11y::is_apply_button(widget) {
        return false;
    }
    let mut at = widget.parent();
    while let Some(parent) = at {
        if let Some(row) = parent.downcast_ref::<adw::EntryRow>() {
            return !adw::prelude::EntryRowExt::shows_apply_button(row);
        }
        at = parent.parent();
    }
    false
}

/// Accessibility and hit-target problems of every button under `root`, popover contents
/// included (a popover is audited while closed, as long as its button is shown): no accessible
/// name, or smaller than `min` px in either direction (natural size, so it works unmapped).
pub fn button_problems(root: &gtk4::Widget, min: i32) -> Vec<String> {
    use gtk4::prelude::*;
    let mut out = Vec::new();
    for widget in audited_buttons(root) {
        let named = widget
            .downcast_ref::<gtk4::Button>()
            .and_then(|b| b.label())
            .is_some_and(|l| !l.is_empty())
            || widget
                .downcast_ref::<gtk4::MenuButton>()
                .and_then(|b| b.label())
                .is_some_and(|l| !l.is_empty())
            || gtk4::test_accessible_has_property(
                widget.upcast_ref::<gtk4::Widget>(),
                gtk4::AccessibleProperty::Label,
            )
            || descendants(&widget).iter().any(|w| {
                w.downcast_ref::<gtk4::Label>()
                    .is_some_and(|l| !l.text().is_empty())
            });
        let describe = || describe_button(&widget);
        if !named {
            out.push(format!("{} has no accessible name", describe()));
        }
        let (w, h) = (
            widget.measure(gtk4::Orientation::Horizontal, -1).1,
            widget.measure(gtk4::Orientation::Vertical, -1).1,
        );
        if w < min || h < min {
            out.push(format!("{} is {w}x{h}, under {min}", describe()));
        }
    }
    out
}

/// Describes every `.card-section` and `.code-block` under `root` that has no Copy button.
pub fn blocks_without_copy(root: &gtk4::Widget) -> Vec<String> {
    use gtk4::prelude::*;
    descendants(root)
        .into_iter()
        .filter(|w| w.has_css_class("card-section") || w.has_css_class("code-block"))
        .filter(|block| {
            !descendants(block).iter().any(|w| {
                w.is::<gtk4::Button>()
                    && w.tooltip_text()
                        .is_some_and(|tip| tip.to_lowercase().starts_with("copy"))
            })
        })
        .map(|block| {
            format!(
                "{} ({}) has no Copy button",
                block.type_().name(),
                block.css_classes().join(".")
            )
        })
        .collect()
}

/// A button for a failure message: its type, CSS classes and the ancestors above it, with a row's title.
fn describe_button(widget: &gtk4::Widget) -> String {
    use gtk4::prelude::*;
    let mut place = Vec::new();
    let mut at = widget.parent();
    while let Some(parent) = at {
        if place.len() == 6 {
            break;
        }
        let title = parent
            .downcast_ref::<adw::PreferencesRow>()
            .map(|row| format!(" {:?}", adw::prelude::PreferencesRowExt::title(row)))
            .unwrap_or_default();
        place.push(format!(
            "{}({}){title}",
            parent.type_().name(),
            parent.css_classes().join(".")
        ));
        at = parent.parent();
    }
    format!(
        "{} ({}) in {}",
        widget.type_().name(),
        widget.css_classes().join("."),
        place.join(" < ")
    )
}

/// Whether `widget` and every ancestor is visible (a hidden widget measures 0x0), except that a
/// popover counts as visible whenever its own parent is: its contents are built and measured
/// while it is closed, and are what opens on a click.
pub fn shown_or_in_popover(widget: &gtk4::Widget) -> bool {
    use gtk4::prelude::*;
    let mut at = Some(widget.clone());
    while let Some(w) = at {
        if !w.is::<gtk4::Popover>() && !w.is_visible() {
            return false;
        }
        at = w.parent();
    }
    true
}

/// Every `Button`, `MenuButton` and `ToggleButton` under `root` (popover contents included) that
/// shows an icon and no text, yet has no explicit accessible label. A tooltip alone does not
/// count: it is not reliably exposed as a name.
pub fn icon_only_without_label(root: &gtk4::Widget) -> Vec<String> {
    use gtk4::prelude::*;
    let mut out = Vec::new();
    for widget in audited_buttons(root) {
        let icon_name = if let Some(b) = widget.downcast_ref::<gtk4::Button>() {
            b.icon_name().filter(|n| !n.is_empty())
        } else if let Some(b) = widget.downcast_ref::<gtk4::MenuButton>() {
            b.icon_name().filter(|n| !n.is_empty())
        } else {
            None
        };
        let has_text = descendants(&widget).iter().any(|w| {
            w.downcast_ref::<gtk4::Label>()
                .is_some_and(|l| !l.text().is_empty())
        });
        let has_icon = icon_name.is_some()
            || descendants(&widget)
                .iter()
                .any(|w| w.is::<gtk4::Image>() || w.is::<gtk4::Picture>());
        if has_icon
            && !has_text
            && !gtk4::test_accessible_has_property(&widget, gtk4::AccessibleProperty::Label)
        {
            out.push(format!(
                "{} shows an icon with no text and no accessible label (tooltip {:?})",
                describe_button(&widget),
                widget.tooltip_text()
            ));
        }
    }
    out
}

/// The X keysyms [`XKeyboard::tap`] presses.
pub mod keysym {
    pub const F6: u64 = 0xffc3;
    pub const SHIFT_L: u64 = 0xffe1;
}

/// A keyboard on a window's X display, for display tests that need a real key press: the key
/// goes through the X server's XTest extension and comes back the whole way a real one does
/// (the window's capture phase, the focused widget, then each ancestor's bubble phase and key
/// bindings). libXtst and the GDK/Xlib calls are looked up at run time with `dlopen`/`dlsym`,
/// only by the test that asks, so nothing here is linked into any binary.
#[cfg(target_os = "linux")]
pub struct XKeyboard {
    xdisplay: *mut std::ffi::c_void,
    xid: std::ffi::c_ulong,
    keycode: unsafe extern "C" fn(*mut std::ffi::c_void, std::ffi::c_ulong) -> u8,
    set_focus: unsafe extern "C" fn(
        *mut std::ffi::c_void,
        std::ffi::c_ulong,
        std::ffi::c_int,
        std::ffi::c_ulong,
    ) -> std::ffi::c_int,
    flush: unsafe extern "C" fn(*mut std::ffi::c_void) -> std::ffi::c_int,
    fake: unsafe extern "C" fn(
        *mut std::ffi::c_void,
        std::ffi::c_uint,
        std::ffi::c_int,
        std::ffi::c_ulong,
    ) -> std::ffi::c_int,
    /// The window, kept alive while its X window id is used.
    _window: gtk4::Window,
}

#[cfg(target_os = "linux")]
impl XKeyboard {
    /// The keyboard for `window` (realized, on the X11 test display), or why there is none: not
    /// X11, libXtst not installed (`libXtst.so.6`), or no XTest on the display. A test given
    /// `Err` says so and skips what needs the keyboard.
    pub fn open(window: &impl gtk4::prelude::IsA<gtk4::Window>) -> Result<Self, String> {
        use gtk4::glib::translate::ToGlibPtr;
        use gtk4::prelude::*;
        use std::ffi::{c_int, c_ulong, c_void, CStr};

        /// `name` from the library `lib` (already loaded, or loaded now), as a `T`.
        ///
        /// SAFETY: `T` must be the function pointer type the library declares for `name`.
        unsafe fn symbol<T: Copy>(lib: &CStr, name: &CStr) -> Result<T, String> {
            let handle = libc::dlopen(lib.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if handle.is_null() {
                return Err(format!("{} is not installed", lib.to_string_lossy()));
            }
            let found = libc::dlsym(handle, name.as_ptr());
            if found.is_null() {
                return Err(format!(
                    "{} has no {}",
                    lib.to_string_lossy(),
                    name.to_string_lossy()
                ));
            }
            Ok(std::mem::transmute_copy(&found))
        }
        type QueryExtension = unsafe extern "C" fn(
            *mut c_void,
            *mut c_int,
            *mut c_int,
            *mut c_int,
            *mut c_int,
        ) -> c_int;
        type XDisplayOf = unsafe extern "C" fn(*mut gtk4::gdk::ffi::GdkDisplay) -> *mut c_void;
        type XidOf = unsafe extern "C" fn(*mut gtk4::gdk::ffi::GdkSurface) -> c_ulong;

        let window: &gtk4::Window = window.upcast_ref();
        let display = WidgetExt::display(window);
        if display.type_().name() != "GdkX11Display" {
            return Err(format!(
                "the display is {}, not X11",
                display.type_().name()
            ));
        }
        let surface = NativeExt::surface(window).ok_or("the window is not realized")?;
        let (gtk, x11, xtst) = (c"libgtk-4.so.1", c"libX11.so.6", c"libXtst.so.6");
        // SAFETY: each symbol is given the type its library declares; the display and surface
        // are live X11 GDK objects, and this runs on the main thread that owns the connection.
        unsafe {
            let query: QueryExtension = symbol(xtst, c"XTestQueryExtension")?;
            let fake = symbol(xtst, c"XTestFakeKeyEvent")?;
            let xdisplay_of: XDisplayOf = symbol(gtk, c"gdk_x11_display_get_xdisplay")?;
            let xid_of: XidOf = symbol(gtk, c"gdk_x11_surface_get_xid")?;
            let xdisplay = xdisplay_of(display.to_glib_none().0);
            if xdisplay.is_null() {
                return Err("no X connection".into());
            }
            let (mut event, mut error, mut major, mut minor) = (0, 0, 0, 0);
            if query(xdisplay, &mut event, &mut error, &mut major, &mut minor) == 0 {
                return Err("the display has no XTest extension".into());
            }
            Ok(Self {
                xdisplay,
                xid: xid_of(surface.to_glib_none().0),
                keycode: symbol(x11, c"XKeysymToKeycode")?,
                set_focus: symbol(x11, c"XSetInputFocus")?,
                flush: symbol(x11, c"XFlush")?,
                fake,
                _window: window.clone(),
            })
        }
    }

    /// Presses and releases `keysym`, with Shift held when `shift`, after giving the window the
    /// X input focus (no window manager runs on the test display to give it). Only sends the
    /// events: pump the main loop until what the key does is seen.
    pub fn tap(&self, keysym: u64, shift: bool) {
        use std::ffi::{c_uint, c_ulong};
        // SAFETY: the pointers came from `open` for a display and window still alive (the
        // window is held), and this runs on the main thread that owns the connection.
        unsafe {
            // RevertToParent, CurrentTime.
            (self.set_focus)(self.xdisplay, self.xid, 2, 0);
            let code = |sym: u64| -> c_uint {
                let code = (self.keycode)(self.xdisplay, sym as c_ulong);
                assert!(code != 0, "no key makes keysym {sym:#x}");
                c_uint::from(code)
            };
            let (key, shift_key) = (code(keysym), code(keysym::SHIFT_L));
            if shift {
                (self.fake)(self.xdisplay, shift_key, 1, 0);
            }
            (self.fake)(self.xdisplay, key, 1, 0);
            (self.fake)(self.xdisplay, key, 0, 0);
            if shift {
                (self.fake)(self.xdisplay, shift_key, 0, 0);
            }
            (self.flush)(self.xdisplay);
        }
    }
}

/// Runs the loop until nothing has happened for 100 ms (layout, scrolling and idle work have
/// finished), giving up after 1 s (a spinner never goes quiet). A bounded poll on quiescence, not a fixed sleep.
pub fn settle(ctx: &glib::MainContext) {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut quiet_since = Instant::now();
    while Instant::now() < deadline && quiet_since.elapsed() < Duration::from_millis(100) {
        if ctx.iteration(false) {
            quiet_since = Instant::now();
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[cfg(test)]
mod guard_tests {
    use std::path::{Path, PathBuf};

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// No test can start GTK or libadwaita without the virtual-display guard: the raw calls
    /// live only in this file (and the integration test's own copy of the check).
    #[test]
    fn gtk_is_initialised_only_through_the_guard() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        rust_files(&root.join("src"), &mut files);
        rust_files(&root.join("tests"), &mut files);
        assert!(!files.is_empty(), "no source files found under {root:?}");
        let mut bad = Vec::new();
        for file in files {
            let rel = file.strip_prefix(root).unwrap_or(&file).to_path_buf();
            if rel == Path::new("src/testutil.rs") {
                continue;
            }
            let gtk_allowed = rel == Path::new("tests/icons.rs");
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for (n, line) in text.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                let raw_gtk = line.contains("gtk4::init(") || line.contains("gtk::init(");
                if (raw_gtk && !gtk_allowed) || line.contains("adw::init(") {
                    bad.push(format!("{}:{}: {}", rel.display(), n + 1, line.trim()));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "initialise GTK through testutil::gtk_init / adw_init / native_init:\n{}",
            bad.join("\n")
        );
    }
}

#[cfg(test)]
mod real_keys_tests {
    use super::real_keys_required_for;

    #[test]
    fn real_keys_are_required_only_on_ci() {
        assert!(real_keys_required_for(Some("true")));
        assert!(real_keys_required_for(Some("1")));
        assert!(!real_keys_required_for(None));
        assert!(!real_keys_required_for(Some("")));
        assert!(!real_keys_required_for(Some("false")));
        assert!(!real_keys_required_for(Some("0")));
    }
}
