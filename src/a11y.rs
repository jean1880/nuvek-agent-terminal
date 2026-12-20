use adw::prelude::*;

/// Names the increase and decrease buttons inside `spin` after what it sets.
pub fn name_spin_buttons(spin: &gtk4::SpinButton, what: &str) {
    let mut child = spin.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if !widget.is::<gtk4::Button>() {
            continue;
        }
        let verb = if widget.has_css_class("up") {
            "Increase"
        } else if widget.has_css_class("down") {
            "Decrease"
        } else {
            continue;
        };
        widget.update_property(&[gtk4::accessible::Property::Label(&format!("{verb} {what}"))]);
    }
}

/// Whether `widget` is an entry row's apply button, on any libadwaita the app supports.
pub fn is_apply_button(widget: &gtk4::Widget) -> bool {
    if !widget.is::<gtk4::Button>() {
        return false;
    }
    if widget.has_css_class("apply-button") {
        return true;
    }
    if !(widget.has_css_class("suggested-action") && widget.has_css_class("circular")) {
        return false;
    }
    let mut at = widget.parent();
    while let Some(parent) = at {
        if parent.has_css_class("suffixes") || parent.has_css_class("prefixes") {
            return false;
        }
        if parent.is::<adw::EntryRow>() {
            return true;
        }
        at = parent.parent();
    }
    false
}

/// Names the checkmark button an entry row has.
pub fn name_apply_button(row: &adw::EntryRow) {
    let mut stack = vec![row.clone().upcast::<gtk4::Widget>()];
    while let Some(widget) = stack.pop() {
        if is_apply_button(&widget) {
            widget.update_property(&[gtk4::accessible::Property::Label("Apply")]);
            return;
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            stack.push(c);
        }
    }
}
