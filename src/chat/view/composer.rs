use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use agent_core::commands::{
    builtins, completion_items_with, detect_trigger, CompletionItem, CompletionKind, Trigger,
    TriggerKind,
};
use agent_core::saved_prompts::Resolved;
use agent_kit::worktree::HeadBranch;
use gtk4::prelude::*;
use gtk4::{gdk, glib};
use sourceview5::prelude::*;

use super::cards::{label, wrap_words};
use super::typeahead::{apply_completion, Key, KeyOutcome, LatestRequest, Popup};
use super::typed_text::TypedText;

/// Reads a thread's branch for a saved prompt's `{branch}`.
pub type BranchReader = Box<dyn FnOnce() -> HeadBranch + Send + 'static>;

const FILE_DEBOUNCE: Duration = Duration::from_millis(120);

fn keys_pass_to_ime(preedit_active: bool, key: Key) -> bool {
    preedit_active
        && matches!(
            key,
            Key::Enter | Key::Up | Key::Down | Key::Tab | Key::Escape
        )
}

fn reset_preedit(active: &Cell<bool>) {
    active.set(false);
}

/// Whether a pasted or dropped file is one the composer attaches, by its extension.
pub fn looks_like_image(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "gif"
        )
    })
}

/// A file's name as a toast names it.
pub fn file_label(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "The image".to_owned())
}

/// Per-thread prompt recall.
#[derive(Debug, Default)]
struct PromptHistory {
    entries: Vec<String>,
    index: Option<usize>,
    draft: String,
}

impl PromptHistory {
    fn replace(&mut self, entries: Vec<String>) {
        self.entries = entries;
        self.reset();
    }

    fn record(&mut self, text: &str) {
        if !text.is_empty() && self.entries.last().is_none_or(|last| last != text) {
            self.entries.push(text.to_owned());
        }
        self.reset();
    }

    fn move_up(&mut self, current: &str) -> Option<&str> {
        let index = match self.index {
            Some(index) => index.checked_sub(1).unwrap_or(index),
            None => {
                self.draft = current.to_owned();
                self.entries.len().checked_sub(1)?
            }
        };
        self.index = Some(index);
        self.entries.get(index).map(String::as_str)
    }

    fn move_down(&mut self) -> Option<&str> {
        let index = self.index?;
        if index + 1 < self.entries.len() {
            let next = index + 1;
            self.index = Some(next);
            return self.entries.get(next).map(String::as_str);
        }
        self.index = None;
        Some(&self.draft)
    }

    fn reset(&mut self) {
        self.index = None;
        self.draft.clear();
    }
}

#[cfg(test)]
mod history_tests {
    use super::PromptHistory;

    #[test]
    fn arrows_walk_history_and_restore_the_draft() {
        let mut history = PromptHistory::default();
        history.record("first");
        history.record("second");

        assert_eq!(history.move_up("unfinished"), Some("second"));
        assert_eq!(history.move_up("second"), Some("first"));
        assert_eq!(history.move_down(), Some("second"));
        assert_eq!(history.move_down(), Some("unfinished"));
        assert_eq!(history.move_down(), None);
    }

    #[test]
    fn consecutive_duplicates_do_not_fill_history() {
        let mut history = PromptHistory::default();
        history.record("same");
        history.record("same");
        assert_eq!(history.entries, ["same"]);
    }
}

/// One row of the popup.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Command(CompletionItem),
    File(String),
}

/// What the composer asks of the view.
pub trait ComposerHost {
    /// Enter on a non-empty prompt.
    fn submit(&self, text: &str);
    fn interrupt(&self);
    /// Whether a turn is running.
    fn running(&self) -> bool;
    /// A built-in was chosen from the popup.
    fn run_builtin(&self, name: &str);
    /// Candidates for a `/` or `$` trigger.
    fn command_items(&self, trigger: &Trigger) -> Vec<CompletionItem>;
    /// Asks for `@` suggestions.
    fn request_files(&self, query: &str) -> Option<String>;
    fn placeholder(&self) -> String;
    /// Pulls the most recently queued prompt out of the queue to allow editing, if any.
    fn pop_queued_prompt(&self) -> Option<String> {
        None
    }
    /// Submits the input when Enter is pressed with images staged.
    fn submit_input(&self, input: crate::chat::PromptInput) -> bool {
        if input.images.is_empty() {
            self.submit(&input.text);
            true
        } else {
            false
        }
    }
    /// Pops the queued prompt with the images it carried.
    fn pop_queued_input(&self) -> Option<crate::chat::PromptInput> {
        self.pop_queued_prompt().map(crate::chat::PromptInput::text)
    }
    /// The tray's fit warning for the current agent.
    fn image_note(&self) -> Option<String> {
        None
    }
    /// A sentence for the user about the composer's images.
    fn notify(&self, _text: &str) {}
    /// A saved prompt was chosen.
    fn expand_saved(
        &self,
        _name: &str,
        _draft: &str,
        _selection: Option<&str>,
        _branch: Option<&HeadBranch>,
    ) -> Option<Resolved> {
        None
    }
    /// How to read the branch for saved prompt `name`, when its text asks for `{branch}`.
    fn saved_branch_reader(&self, _name: &str) -> Option<BranchReader> {
        None
    }
    /// Launches Ask Several Agents pre-filled with the current draft text.
    fn ask_several(&self, _draft: &str) {}
    /// Opens the schedule creation dialog seeded with the composer's current draft.
    fn schedule(&self, _draft: &str, _has_images: bool) {}
}

pub struct Composer {
    root: gtk4::Box,
    tray: Rc<super::tray::Tray>,
    attach: gtk4::Button,
    view: sourceview5::View,
    buffer: sourceview5::Buffer,
    send: gtk4::Button,
    ask_several_btn: gtk4::Button,
    schedule_btn: gtk4::Button,
    send_popover: gtk4::Popover,
    placeholder: gtk4::Label,
    popover: gtk4::Popover,
    pop_scroller: gtk4::ScrolledWindow,
    list: gtk4::ListBox,
    popup: RefCell<Popup>,
    entries: RefCell<Vec<Entry>>,
    trigger: RefCell<Option<Trigger>>,
    files: Rc<RefCell<LatestRequest>>,
    file_timer: Rc<RefCell<Option<glib::SourceId>>>,
    history: RefCell<PromptHistory>,
    editing: Cell<bool>,
    typed: RefCell<TypedText>,
    preedit_active: Cell<bool>,
    host: RefCell<Option<std::rc::Weak<dyn ComposerHost>>>,
    me: RefCell<std::rc::Weak<Self>>,
    saved_seq: Cell<u64>,
}

impl Composer {
    pub fn new() -> Rc<Self> {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .accessible_role(gtk4::AccessibleRole::Region)
            .build();
        root.update_property(&[gtk4::accessible::Property::Label("Message composer")]);
        root.add_css_class("composer");
        let tray = super::tray::Tray::new();
        root.append(tray.widget());
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        root.append(&row);
        let attach = gtk4::Button::from_icon_name("at-mail-attachment-symbolic");
        attach.add_css_class("flat");
        attach.add_css_class("circular");
        attach.add_css_class("attach-button");
        attach.set_valign(gtk4::Align::End);
        attach.set_tooltip_text(Some("Attach Images…"));
        attach.update_property(&[gtk4::accessible::Property::Label("Attach images")]);
        row.append(&attach);

        let buffer = sourceview5::Buffer::new(None);
        buffer.set_highlight_matching_brackets(false);
        super::cards::apply_scheme(&buffer);
        let view = sourceview5::View::with_buffer(&buffer);
        view.set_wrap_mode(gtk4::WrapMode::WordChar);
        view.set_accepts_tab(false);
        view.set_top_margin(10);
        view.set_bottom_margin(10);
        view.set_left_margin(14);
        view.set_right_margin(14);
        view.add_css_class("composer-view");
        view.set_hexpand(true);
        view.update_property(&[
            gtk4::accessible::Property::Label("Prompt"),
            gtk4::accessible::Property::MultiLine(true),
            gtk4::accessible::Property::Autocomplete(gtk4::AccessibleAutocomplete::List),
            gtk4::accessible::Property::HasPopup(true),
        ]);
        view.update_state(&[gtk4::accessible::State::Expanded(Some(false))]);

        let scroller = gtk4::ScrolledWindow::new();
        scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        scroller.set_propagate_natural_height(true);
        scroller.set_max_content_height(220);
        scroller.set_min_content_height(24);
        scroller.set_child(Some(&view));
        scroller.set_hexpand(true);
        scroller.set_overflow(gtk4::Overflow::Hidden);
        scroller.add_css_class("composer-field");

        let placeholder = label("", &["composer-placeholder"]);
        placeholder.set_can_target(false);
        placeholder.set_valign(gtk4::Align::Start);
        placeholder.set_margin_top(10);
        placeholder.set_margin_start(16);
        placeholder.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&scroller));
        overlay.add_overlay(&placeholder);
        overlay.set_hexpand(true);
        row.append(&overlay);

        let send = gtk4::Button::from_icon_name("at-go-up-symbolic");
        send.add_css_class("circular");
        send.add_css_class("send-button");
        send.set_valign(gtk4::Align::End);
        send.set_tooltip_text(Some("Send (Enter)"));
        send.update_property(&[gtk4::accessible::Property::Label("Send message")]);
        row.append(&send);

        let ask_several_btn = gtk4::Button::builder()
            .label("Ask Several Agents…")
            .css_classes(["flat"])
            .build();
        let schedule_btn = gtk4::Button::builder()
            .label("Schedule…")
            .css_classes(["flat"])
            .build();
        let menu_box = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        menu_box.append(&ask_several_btn);
        menu_box.append(&schedule_btn);
        let send_popover = gtk4::Popover::builder()
            .child(&menu_box)
            .position(gtk4::PositionType::Top)
            .build();
        let send_menu = gtk4::MenuButton::builder()
            .icon_name("at-pan-down-symbolic")
            .popover(&send_popover)
            .tooltip_text("More send options")
            .valign(gtk4::Align::End)
            .css_classes(["flat", "circular"])
            .build();
        send_menu.update_property(&[gtk4::accessible::Property::Label("More send options")]);
        row.append(&send_menu);

        let list = gtk4::ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::Single);
        list.add_css_class("typeahead-list");
        list.set_can_focus(false);
        list.update_property(&[gtk4::accessible::Property::Label("Prompt suggestions")]);
        view.update_relation(&[gtk4::accessible::Relation::Controls(&[list.upcast_ref()])]);
        let pop_scroller = gtk4::ScrolledWindow::new();
        pop_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        pop_scroller.set_propagate_natural_height(true);
        pop_scroller.set_max_content_height(300);
        pop_scroller.set_propagate_natural_width(true);
        pop_scroller.set_min_content_width(160);
        pop_scroller.set_max_content_width(480);
        list.set_size_request(320, -1);
        pop_scroller.set_child(Some(&list));
        let popover = gtk4::Popover::new();
        popover.set_autohide(false);
        popover.set_has_arrow(false);
        popover.set_can_focus(false);
        popover.set_position(gtk4::PositionType::Top);
        popover.set_halign(gtk4::Align::Start);
        popover.add_css_class("typeahead");
        popover.set_child(Some(&pop_scroller));
        popover.set_parent(&view);

        let composer = Rc::new(Self {
            root,
            tray,
            attach,
            view,
            buffer,
            send,
            ask_several_btn,
            schedule_btn,
            send_popover,
            placeholder,
            popover,
            pop_scroller,
            list,
            popup: RefCell::new(Popup::default()),
            entries: RefCell::new(Vec::new()),
            trigger: RefCell::new(None),
            files: Rc::new(RefCell::new(LatestRequest::default())),
            file_timer: Rc::new(RefCell::new(None)),
            history: RefCell::default(),
            editing: Cell::new(false),
            typed: RefCell::default(),
            preedit_active: Cell::new(false),
            host: RefCell::new(None),
            me: RefCell::new(std::rc::Weak::new()),
            saved_seq: Cell::new(0),
        });
        *composer.me.borrow_mut() = Rc::downgrade(&composer);
        composer.connect_signals();
        composer
    }

    pub fn widget(&self) -> &gtk4::Box {
        &self.root
    }

    pub fn set_host(&self, host: std::rc::Weak<dyn ComposerHost>) {
        *self.host.borrow_mut() = Some(host);
        self.refresh_placeholder();
    }

    fn host(&self) -> Option<Rc<dyn ComposerHost>> {
        self.host.borrow().as_ref().and_then(std::rc::Weak::upgrade)
    }

    pub fn grab_focus(&self) {
        self.view.grab_focus();
    }

    /// The text field, where typing goes.
    pub fn field(&self) -> gtk4::Widget {
        self.view.clone().upcast()
    }

    /// Whether the text view is its window's focus widget.
    #[cfg(test)]
    pub fn is_focus(&self) -> bool {
        self.view.is_focus()
    }

    /// The popover is parented to the text view and must be unparented before it goes.
    pub fn dispose(&self) {
        self.cancel_file_timer();
        if self.popover.parent().is_some() {
            self.popover.unparent();
        }
    }

    pub fn text(&self) -> String {
        let (s, e) = self.buffer.bounds();
        self.buffer.text(&s, &e, false).to_string()
    }

    pub fn set_text(&self, text: &str) {
        self.editing.set(true);
        self.buffer.set_text(text);
        self.editing.set(false);
        reset_preedit(&self.preedit_active);
        self.refresh_placeholder();
        self.refresh_trigger();
    }

    /// Puts the user's own message back in the box, with the permission to run it had.
    fn put_back(&self, text: &str, may_run: bool) {
        self.set_text(text);
        if may_run {
            self.typed.borrow_mut().restore_start(text);
        }
    }

    /// Puts a suggested reply in the box with the cursor after it, and focuses the box.
    pub fn fill(&self, text: &str) {
        let draft = self.text();
        if draft.trim().is_empty() {
            self.set_text(text);
        } else {
            self.set_text(&format!("{} {text}", draft.trim_end()));
        }
        self.buffer.place_cursor(&self.buffer.end_iter());
        self.view.grab_focus();
    }

    /// Appends `block` at the cursor, set apart by a blank line, and focuses the box.
    pub fn insert_block(&self, block: &str) {
        let cursor = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let before = self.buffer.text(&self.buffer.start_iter(), &cursor, false);
        let after = self.buffer.text(&cursor, &self.buffer.end_iter(), false);
        let text = block_with_separators(&before, block, &after);
        self.editing.set(true);
        self.buffer.insert_at_cursor(&text);
        self.editing.set(false);
        reset_preedit(&self.preedit_active);
        self.refresh_placeholder();
        self.refresh_trigger();
        self.view.grab_focus();
    }

    /// Whether the cursor sits after the last character.
    #[cfg(test)]
    pub fn cursor_at_end(&self) -> bool {
        self.buffer.cursor_position() == self.buffer.char_count()
    }

    pub fn clear(&self) {
        self.set_text("");
        self.close_popup();
    }

    pub fn has_images(&self) -> bool {
        !self.tray.images().is_empty()
    }

    /// Seeds recall from a thread reopened from its persisted transcript.
    pub fn set_history(&self, entries: Vec<String>) {
        self.history.borrow_mut().replace(entries);
    }

    /// Switches the composer between send and stop.
    pub fn set_running(&self, running: bool, stop_note: Option<&str>) {
        if running {
            self.send.set_icon_name("at-media-playback-stop-symbolic");
            self.send.add_css_class("stop");
            let tooltip = match stop_note {
                Some(note) => format!("Stop (Esc). {note}"),
                None => "Stop (Esc)".to_owned(),
            };
            self.send.set_tooltip_text(Some(&tooltip));
            self.send.update_property(&[
                gtk4::accessible::Property::Label("Stop turn"),
                gtk4::accessible::Property::Description(&tooltip),
            ]);
        } else {
            self.send.set_icon_name("at-go-up-symbolic");
            self.send.remove_css_class("stop");
            self.send.set_tooltip_text(Some("Send (Enter)"));
            self.send.update_property(&[
                gtk4::accessible::Property::Label("Send message"),
                gtk4::accessible::Property::Description("Send (Enter)"),
            ]);
        }
    }

    pub fn refresh_placeholder(&self) {
        if let Some(host) = self.host() {
            let text = if self.tray.is_empty() {
                host.placeholder()
            } else {
                "Add a message, or press Enter to send".to_owned()
            };
            if self.placeholder.text() != text {
                self.placeholder.set_text(&text);
            }
            self.tray.set_note(host.image_note().as_deref());
        }
        self.placeholder.set_visible(self.buffer.char_count() == 0);
        self.refresh_accessibility();
    }

    /// Keeps the editable field's name stable and exposes its changing hint and completion.
    fn refresh_accessibility(&self) {
        let mut description = format!(
            "{} Enter sends; Shift+Enter adds a line.",
            self.placeholder.text()
        );
        let popup = self.popup.borrow();
        if popup.is_open() {
            if let Some(entry) = self.entries.borrow().get(popup.selected()) {
                description.push_str(&format!(
                    " Suggestion {} of {}: {}. Up and Down choose; Tab or Enter accepts; Escape dismisses.",
                    popup.selected() + 1,
                    self.entries.borrow().len(),
                    entry_description(entry)
                ));
            }
        }
        self.view.update_property(&[
            gtk4::accessible::Property::Description(&description),
            gtk4::accessible::Property::Placeholder(&self.placeholder.text()),
        ]);
        self.view
            .update_state(&[gtk4::accessible::State::Expanded(Some(popup.is_open()))]);
    }

    /// What the placeholder currently says.
    #[cfg(test)]
    pub fn placeholder_text(&self) -> String {
        self.placeholder.text().to_string()
    }

    /// Whether the send button is the stop button.
    #[cfg(test)]
    pub fn shows_stop(&self) -> bool {
        self.send.has_css_class("stop")
    }

    /// Returns what turns keys into text for the field, an input method included.
    fn input_context(&self) -> Option<gtk4::IMContext> {
        let controllers = self.view.observe_controllers();
        (0..controllers.n_items())
            .filter_map(|at| controllers.item(at))
            .filter_map(|c| c.downcast::<gtk4::EventControllerKey>().ok())
            .find_map(|keys| keys.im_context())
    }

    /// Types text as the keyboard or an input method does.
    #[cfg(test)]
    pub fn type_text(&self, text: &str) {
        let input = self.input_context().expect("an input context");
        input.emit_by_name::<()>("commit", &[&text]);
    }

    /// Presses Enter in the field.
    #[cfg(test)]
    pub fn press_enter(&self) {
        let pressed = self.on_key(gdk::Key::Return, gdk::ModifierType::empty());
        assert_eq!(pressed, glib::Propagation::Stop);
    }

    /// Follows which characters come from the keyboard, since only those can start a command.
    fn follow_typing(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.buffer.connect_insert_text(move |_, at, text| {
            if let Some(c) = weak.upgrade() {
                let mut typed = c.typed.borrow_mut();
                let at = usize::try_from(at.offset()).unwrap_or(0);
                typed.insert(at, text.chars().count());
                if c.editing.get() {
                    typed.forget();
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.buffer.connect_delete_range(move |_, start, end| {
            if let Some(c) = weak.upgrade() {
                let at = |iter: &gtk4::TextIter| usize::try_from(iter.offset()).unwrap_or(0);
                let (start, end) = (at(start), at(end));
                let range = start.min(end)..start.max(end);
                c.typed.borrow_mut().delete(range);
            }
        });
        let Some(input) = self.input_context() else {
            tracing::warn!("the message box has no input context, so it cannot run commands");
            return;
        };
        let weak = Rc::downgrade(self);
        input.connect_commit(move |_, text| {
            if let Some(c) = weak.upgrade() {
                c.typed.borrow_mut().commit(text.chars().count());
            }
        });
    }

    fn connect_signals(self: &Rc<Self>) {
        self.follow_typing();
        let weak = Rc::downgrade(self);
        self.view.connect_preedit_changed(move |_, text| {
            if let Some(c) = weak.upgrade() {
                c.preedit_active.set(!text.is_empty());
            }
        });
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, keyval, _, state| match weak.upgrade() {
            Some(c) => c.on_key(keyval, state),
            None => glib::Propagation::Proceed,
        });
        self.view.add_controller(keys);

        let weak = Rc::downgrade(self);
        self.buffer.connect_changed(move |_| {
            if let Some(c) = weak.upgrade() {
                c.refresh_placeholder();
                if !c.editing.get() {
                    c.refresh_trigger();
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.buffer.connect_cursor_position_notify(move |_| {
            if let Some(c) = weak.upgrade() {
                if !c.editing.get() {
                    c.refresh_trigger();
                }
            }
        });

        let weak = Rc::downgrade(self);
        self.attach.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                c.choose_images();
            }
        });
        let weak = Rc::downgrade(self);
        self.view.connect_paste_clipboard(move |view| {
            if weak.upgrade().is_some_and(|c| c.paste_images()) {
                view.stop_signal_emission_by_name("paste-clipboard");
            }
        });
        let weak = Rc::downgrade(self);
        self.tray.connect_changed(move || {
            if let Some(c) = weak.upgrade() {
                c.refresh_placeholder();
            }
        });
        let weak = Rc::downgrade(self);
        self.tray.connect_notify(move |text| {
            if let Some(host) = weak.upgrade().and_then(|c| c.host()) {
                host.notify(text);
            }
        });

        let weak = Rc::downgrade(self);
        self.send.connect_clicked(move |_| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            let Some(host) = c.host() else {
                return;
            };
            if host.running() {
                host.interrupt();
            } else {
                c.submit();
            }
            c.view.grab_focus();
        });

        let weak = Rc::downgrade(self);
        let popover = self.send_popover.downgrade();
        self.ask_several_btn.connect_clicked(move |_| {
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
            let Some(c) = weak.upgrade() else {
                return;
            };
            let draft = c.text();
            if let Some(host) = c.host() {
                host.ask_several(&draft);
            }
        });

        let weak = Rc::downgrade(self);
        self.schedule_btn.connect_clicked(move |_| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            c.send_popover.popdown();
            if let Some(host) = c.host() {
                let text = c.text();
                let has_images = !c.tray.images().is_empty();
                host.schedule(&text, has_images);
            }
        });

        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, row| {
            if let Some(c) = weak.upgrade() {
                let index = usize::try_from(row.index()).unwrap_or(0);
                c.popup.borrow_mut().select(index);
                c.accept(index);
                c.view.grab_focus();
            }
        });

        let focus = gtk4::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(c) = weak.upgrade() {
                reset_preedit(&c.preedit_active);
                let weak = Rc::downgrade(&c);
                glib::timeout_add_local_once(Duration::from_millis(150), move || {
                    if let Some(c) = weak.upgrade() {
                        if !c.view.has_focus() {
                            c.close_popup();
                        }
                    }
                });
            }
        });
        self.view.add_controller(focus);
    }

    fn on_key(&self, keyval: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let key = match keyval {
            gdk::Key::Up | gdk::Key::KP_Up => Key::Up,
            gdk::Key::Down | gdk::Key::KP_Down => Key::Down,
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab => Key::Tab,
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter => Key::Enter,
            gdk::Key::Escape => Key::Escape,
            _ => Key::Other,
        };
        if keys_pass_to_ime(self.preedit_active.get(), key) {
            return glib::Propagation::Proceed;
        }
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let meta = state.contains(gdk::ModifierType::META_MASK)
            || state.contains(gdk::ModifierType::SUPER_MASK)
            || state.contains(gdk::ModifierType::ALT_MASK);
        let modified = shift || ctrl || meta;
        if !modified
            && keyval == gdk::Key::BackSpace
            && self.buffer.char_count() == 0
            && self.tray.focus_last()
        {
            return glib::Propagation::Stop;
        }
        if !modified {
            let token = self.current_token();
            let outcome = self.popup.borrow_mut().key(key, &token);
            match outcome {
                KeyOutcome::NotHandled => {}
                KeyOutcome::Moved(i) => {
                    self.select_row(i);
                    return glib::Propagation::Stop;
                }
                KeyOutcome::Accept(i) => {
                    self.accept(i);
                    return glib::Propagation::Stop;
                }
                KeyOutcome::Dismiss => {
                    self.close_popup();
                    return glib::Propagation::Stop;
                }
            }
        }
        match key {
            Key::Up | Key::Down if !modified && !self.text().contains('\n') => {
                let current = self.text();
                let recalled = match key {
                    Key::Up => {
                        if current.trim().is_empty() && self.tray.is_empty() {
                            if let Some(host) = self.host() {
                                if let Some(queued) = host.pop_queued_input() {
                                    self.put_back(&queued.text, queued.may_run);
                                    if !queued.images.is_empty() {
                                        self.tray.set_images(queued.images);
                                    }
                                    return glib::Propagation::Stop;
                                }
                            }
                        }
                        self.history
                            .borrow_mut()
                            .move_up(&current)
                            .map(str::to_owned)
                    }
                    Key::Down => self.history.borrow_mut().move_down().map(str::to_owned),
                    _ => None,
                };
                if let Some(text) = recalled {
                    self.set_text(&text);
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            }
            Key::Enter if !shift && !ctrl && !meta => {
                self.submit();
                glib::Propagation::Stop
            }
            Key::Escape => match self.host() {
                Some(host) if host.running() => {
                    host.interrupt();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            },
            _ => glib::Propagation::Proceed,
        }
    }

    fn submit(&self) {
        let text = self.text();
        let trimmed = text.trim();
        let Some(host) = self.host() else {
            return;
        };
        if self.tray.preparing() {
            host.notify("An image is still being prepared");
            return;
        }
        let images = self.tray.images();
        if trimmed.is_empty() && images.is_empty() {
            return;
        }
        if !images.is_empty() && trimmed.starts_with('/') {
            host.notify("A command can't carry images");
            return;
        }
        if !images.is_empty() && agent_core::shell_line::parse(trimmed).is_some() {
            host.notify("A line that starts with ! can't carry images");
            return;
        }
        let owned = trimmed.to_owned();
        if !owned.is_empty() {
            self.history.borrow_mut().record(&owned);
        }
        let may_run = self.typed.borrow().starts_shell_line(&text);
        let input = crate::chat::PromptInput {
            text: owned,
            images,
            typed: true,
            may_run,
        };
        if input.images.is_empty() {
            self.clear();
            if !host.submit_input(input) && self.text().is_empty() {
                self.put_back(&text, may_run);
                self.buffer.place_cursor(&self.buffer.end_iter());
            }
            return;
        }
        if host.submit_input(input) {
            self.clear();
            self.tray.clear();
        }
    }

    /// Takes an image in for the next message.
    pub fn add_image(&self, source: crate::attachments::Source, what: String) {
        self.tray.add(source, what);
    }

    /// Tells the user something about the composer's images.
    pub fn notify_host(&self, text: &str) {
        if let Some(host) = self.host() {
            host.notify(text);
        }
    }

    /// Shows the "Drop images to attach" hint while something is dragged over the thread.
    pub fn set_drop_hint(&self, on: bool) {
        self.tray.set_drop_hint(on);
        if on {
            self.root.add_css_class("dropping");
        } else {
            self.root.remove_css_class("dropping");
        }
    }

    /// Opens the file chooser for images.
    fn choose_images(self: &Rc<Self>) {
        let filter = gtk4::FileFilter::new();
        filter.set_name(Some("Images"));
        for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            filter.add_mime_type(mime);
        }
        let filters = gtk4::gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&filter);
        let dialog = gtk4::FileDialog::new();
        dialog.set_title("Attach Images");
        dialog.set_modal(true);
        dialog.set_filters(Some(&filters));
        dialog.set_default_filter(Some(&filter));
        let window = self.root.root().and_downcast::<gtk4::Window>();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(files) = dialog.open_multiple_future(window.as_ref()).await else {
                return;
            };
            let Some(composer) = weak.upgrade() else {
                return;
            };
            for file in files.iter::<gtk4::gio::File>().flatten() {
                if let Some(path) = file.path() {
                    composer.add_image(
                        crate::attachments::Source::File(path.clone()),
                        file_label(&path),
                    );
                }
            }
            composer.view.grab_focus();
        });
    }

    /// Ctrl+V: a text paste stays a text paste, as it always was.
    fn paste_images(self: &Rc<Self>) -> bool {
        let clipboard = self.view.clipboard();
        let formats = clipboard.formats();
        if formats.contains_type(gdk::FileList::static_type()) {
            let weak = Rc::downgrade(self);
            let clipboard = clipboard;
            glib::spawn_future_local(async move {
                let Ok(Some(value)) = clipboard
                    .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT)
                    .await
                    .map(|v| v.get::<gdk::FileList>().ok())
                else {
                    return;
                };
                let Some(composer) = weak.upgrade() else {
                    return;
                };
                let paths: Vec<_> = value.files().iter().filter_map(|f| f.path()).collect();
                if !paths.is_empty() && paths.iter().all(|p| looks_like_image(p)) {
                    for path in paths {
                        let what = file_label(&path);
                        composer.add_image(crate::attachments::Source::File(path), what);
                    }
                } else {
                    let text: Vec<String> = paths
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    composer.buffer.insert_at_cursor(&text.join(" "));
                }
            });
            return true;
        }
        let has_text = formats.contains_type(glib::GString::static_type())
            || formats.contain_mime_type("text/plain")
            || formats.contain_mime_type("text/plain;charset=utf-8");
        if has_text || !formats.contains_type(gdk::Texture::static_type()) {
            return false;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let texture = clipboard.read_texture_future().await;
            let Some(composer) = weak.upgrade() else {
                return;
            };
            match texture {
                Ok(Some(texture)) => composer.add_image(
                    crate::attachments::Source::Texture(texture),
                    "Pasted image".to_owned(),
                ),
                _ => {
                    if let Some(host) = composer.host() {
                        host.notify("The clipboard's image couldn't be read");
                    }
                }
            }
        });
        true
    }

    fn cursor_offset(&self) -> (String, usize) {
        let text = self.text();
        let iter = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let chars = usize::try_from(iter.offset()).unwrap_or(0);
        let byte = text
            .char_indices()
            .nth(chars)
            .map_or(text.len(), |(b, _)| b);
        (text, byte)
    }

    fn current_token(&self) -> String {
        let (text, _) = self.cursor_offset();
        self.trigger
            .borrow()
            .as_ref()
            .and_then(|t| text.get(t.range.clone()).map(str::to_owned))
            .unwrap_or_default()
    }

    /// Re-detects the trigger under the cursor and refreshes the candidates.
    fn refresh_trigger(&self) {
        let (text, cursor) = self.cursor_offset();
        let trigger = detect_trigger(&text, cursor);
        let token = trigger
            .as_ref()
            .and_then(|t| text.get(t.range.clone()))
            .unwrap_or("")
            .to_owned();
        let same = *self.trigger.borrow() == trigger;
        *self.trigger.borrow_mut() = trigger.clone();
        let Some(trigger) = trigger else {
            self.close_popup();
            return;
        };
        if same && self.popover.is_visible() {
            return;
        }
        let Some(host) = self.host() else {
            return;
        };
        match trigger.kind {
            TriggerKind::Slash | TriggerKind::Skill => {
                self.files.borrow_mut().cancel();
                self.cancel_file_timer();
                let entries = host
                    .command_items(&trigger)
                    .into_iter()
                    .map(Entry::Command)
                    .collect();
                self.show_entries(entries, &token);
            }
            TriggerKind::File => {
                self.files.borrow_mut().cancel();
                self.cancel_file_timer();
                let query = trigger.query;
                let host = Rc::downgrade(&host);
                let files = Rc::downgrade(&self.files);
                let timer = Rc::downgrade(&self.file_timer);
                let id = glib::timeout_add_local_once(FILE_DEBOUNCE, move || {
                    if let Some(timer) = timer.upgrade() {
                        timer.borrow_mut().take();
                    }
                    if let (Some(host), Some(files)) = (host.upgrade(), files.upgrade()) {
                        if let Some(id) = host.request_files(&query) {
                            files.borrow_mut().issue(id);
                        }
                    }
                });
                *self.file_timer.borrow_mut() = Some(id);
            }
        }
    }

    fn cancel_file_timer(&self) {
        if let Some(id) = self.file_timer.borrow_mut().take() {
            id.remove();
        }
    }

    /// A `ControlResult` for an `@file` request.
    pub fn file_reply(&self, request: &str, files: Vec<String>) -> bool {
        if !self.files.borrow_mut().accept(request) {
            return false;
        }
        let token = self.current_token();
        let still_file = matches!(&*self.trigger.borrow(), Some(t) if t.kind == TriggerKind::File);
        if still_file {
            self.show_entries(files.into_iter().map(Entry::File).collect(), &token);
        }
        true
    }

    /// The `@` rows the popup shows right now.
    #[cfg(test)]
    pub fn file_entries(&self) -> Vec<String> {
        self.entries
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Entry::File(path) => Some(path.clone()),
                Entry::Command(_) => None,
            })
            .collect()
    }

    pub fn is_waiting_for(&self, request: &str) -> bool {
        self.files.borrow().is_waiting_for(request)
    }

    fn show_entries(&self, entries: Vec<Entry>, token: &str) {
        self.view
            .reset_relation(gtk4::AccessibleRelation::ActiveDescendant);
        while let Some(row) = self.list.row_at_index(0) {
            self.list.remove(&row);
        }
        for (i, e) in entries.iter().enumerate() {
            let row = entry_row(e);
            row.update_relation(&[
                gtk4::accessible::Relation::PosInSet(i32::try_from(i + 1).unwrap_or(i32::MAX)),
                gtk4::accessible::Relation::SetSize(
                    i32::try_from(entries.len()).unwrap_or(i32::MAX),
                ),
            ]);
            self.list.append(&row);
        }
        let open = self.popup.borrow_mut().set_items(entries.len(), token);
        *self.entries.borrow_mut() = entries;
        if open {
            self.select_row(0);
            self.place_popover();
            self.popover.popup();
        } else {
            self.close_popup();
        }
    }

    fn place_popover(&self) {
        let available = self
            .view
            .root()
            .and_then(|root| root.dynamic_cast::<gtk4::Widget>().ok())
            .map(|root| root.width() - 32)
            .filter(|width| *width > 0)
            .unwrap_or(320);
        let width = available.clamp(160, 480);
        self.list.set_size_request(width, -1);
        self.pop_scroller.set_max_content_width(width);
        let range_start = self.trigger.borrow().as_ref().map_or(0, |t| t.range.start);
        let text = self.text();
        let char_offset = text.get(..range_start).map_or(0, |s| s.chars().count());
        let iter = self
            .buffer
            .iter_at_offset(i32::try_from(char_offset).unwrap_or(0));
        let rect = self.view.iter_location(&iter);
        let (x, y) =
            self.view
                .buffer_to_window_coords(gtk4::TextWindowType::Widget, rect.x(), rect.y());
        self.popover
            .set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, rect.height().max(1))));
    }

    fn select_row(&self, i: usize) {
        let index = i32::try_from(i).unwrap_or(0);
        if let Some(row) = self.list.row_at_index(index) {
            self.list.select_row(Some(&row));
            self.view
                .update_relation(&[gtk4::accessible::Relation::ActiveDescendant(
                    row.upcast_ref(),
                )]);
            self.refresh_accessibility();
            if let Some(bounds) = row.compute_bounds(&self.list) {
                let adj = self.pop_scroller.vadjustment();
                let (y, h) = (f64::from(bounds.y()), f64::from(bounds.height()));
                if y < adj.value() {
                    adj.set_value(y);
                } else if y + h > adj.value() + adj.page_size() {
                    adj.set_value(y + h - adj.page_size());
                }
            }
        }
    }

    fn close_popup(&self) {
        self.popup.borrow_mut().close();
        self.popover.popdown();
        self.view
            .reset_relation(gtk4::AccessibleRelation::ActiveDescendant);
        self.refresh_accessibility();
        self.files.borrow_mut().cancel();
        self.cancel_file_timer();
    }

    fn accept(&self, index: usize) {
        let Some(entry) = self.entries.borrow().get(index).cloned() else {
            return;
        };
        let Some(trigger) = self.trigger.borrow().clone() else {
            return;
        };
        let (text, _) = self.cursor_offset();
        self.close_popup();
        match entry {
            Entry::Command(item) if item.kind == CompletionKind::Builtin => {
                let builtin = builtins().iter().find(|b| b.name == item.name);
                match builtin {
                    Some(b) if super::typeahead::runs_immediately(b) => {
                        let (new, cursor) = apply_completion(&text, trigger.range, "");
                        self.replace(&new, cursor);
                        if let Some(host) = self.host() {
                            host.run_builtin(b.name);
                        }
                    }
                    _ => {
                        let (new, cursor) =
                            apply_completion(&text, trigger.range, &item.insert_text);
                        self.replace(&new, cursor);
                    }
                }
            }
            Entry::Command(item) if item.kind == CompletionKind::Saved => {
                self.expand_saved(&item.name, &text, trigger.range);
            }
            Entry::Command(item) => {
                let (new, cursor) = apply_completion(&text, trigger.range, &item.insert_text);
                self.replace(&new, cursor);
            }
            Entry::File(path) => {
                let insert = format!("@{path} ");
                let (new, cursor) = apply_completion(&text, trigger.range, &insert);
                self.replace(&new, cursor);
            }
        }
    }

    /// Puts saved prompt `name`'s text where its `/name` was typed.
    fn expand_saved(&self, name: &str, text: &str, range: std::ops::Range<usize>) {
        let Some(host) = self.host() else {
            return;
        };
        let selection = self.selected_text();
        let seq = self.saved_seq.get().wrapping_add(1);
        self.saved_seq.set(seq);
        let Some(read) = host.saved_branch_reader(name) else {
            self.insert_saved(&*host, name, text, range, selection.as_deref(), None);
            return;
        };
        drop(host);
        let me = self.me.borrow().clone();
        let (name, text) = (name.to_owned(), text.to_owned());
        glib::MainContext::default().spawn_local(async move {
            let branch = gtk4::gio::spawn_blocking(read)
                .await
                .unwrap_or(HeadBranch::Unknown);
            let Some(composer) = me.upgrade() else {
                return;
            };
            if composer.saved_seq.get() != seq || composer.text() != text {
                return;
            }
            let Some(host) = composer.host() else {
                return;
            };
            composer.insert_saved(
                &*host,
                &name,
                &text,
                range,
                selection.as_deref(),
                Some(&branch),
            );
        });
    }

    fn insert_saved(
        &self,
        host: &dyn ComposerHost,
        name: &str,
        text: &str,
        range: std::ops::Range<usize>,
        selection: Option<&str>,
        branch: Option<&HeadBranch>,
    ) {
        let (Some(before), Some(after)) = (text.get(..range.start), text.get(range.end..)) else {
            return;
        };
        let rest = format!("{before}{after}");
        let Some(resolved) = host.expand_saved(name, &rest, selection, branch) else {
            host.notify(&format!("There is no saved prompt /{name} any more"));
            return;
        };
        let (new, _) = apply_completion(text, range.clone(), &resolved.text);
        let at = |offset: usize| range.start + offset;
        self.replace(&new, at(resolved.cursor));
        if let Some(first) = resolved.unresolved.first() {
            self.select_bytes(&new, at(first.range.start)..at(first.range.end));
        }
        self.view.grab_focus();
    }

    /// The text selected in the composer, if any.
    fn selected_text(&self) -> Option<String> {
        let (start, end) = self.buffer.selection_bounds()?;
        let text = self.buffer.text(&start, &end, false).to_string();
        (!text.is_empty()).then_some(text)
    }

    /// Selects the byte range `range` of `text`.
    fn select_bytes(&self, text: &str, range: std::ops::Range<usize>) {
        let chars = |byte: usize| {
            text.get(..byte)
                .map_or(0, |s| i32::try_from(s.chars().count()).unwrap_or(i32::MAX))
        };
        let start = self.buffer.iter_at_offset(chars(range.start));
        let end = self.buffer.iter_at_offset(chars(range.end));
        self.editing.set(true);
        self.buffer.select_range(&start, &end);
        self.editing.set(false);
    }

    fn replace(&self, text: &str, cursor_byte: usize) {
        self.editing.set(true);
        self.buffer.set_text(text);
        let chars = text.get(..cursor_byte).map_or(0, |s| s.chars().count());
        let iter = self
            .buffer
            .iter_at_offset(i32::try_from(chars).unwrap_or(i32::MAX));
        self.buffer.place_cursor(&iter);
        self.editing.set(false);
        *self.trigger.borrow_mut() = None;
        self.refresh_placeholder();
    }
}

fn entry_row(entry: &Entry) -> gtk4::ListBoxRow {
    let row = gtk4::ListBoxRow::new();
    row.set_can_focus(false);
    row.update_property(&[gtk4::accessible::Property::Label(&entry_description(entry))]);
    let b = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    b.add_css_class("typeahead-row");
    match entry {
        Entry::Command(item) => {
            let (badge, sigil) = item.kind.badge();
            let badge = label(badge, &["kind-badge", &format!("badge-{badge}")]);
            badge.set_valign(gtk4::Align::Center);
            b.append(&badge);
            let name = label(&format!("{sigil}{}", item.name), &["typeahead-name"]);
            name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            name.set_max_width_chars(18);
            b.append(&name);
            if let Some(h) = &item.hint {
                let hint = label(h, &["typeahead-hint"]);
                wrap_words(&hint);
                hint.set_max_width_chars(18);
                b.append(&hint);
            }
            let d = label(&item.description, &["typeahead-desc"]);
            d.set_hexpand(true);
            d.set_xalign(1.0);
            d.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            b.append(&d);
        }
        Entry::File(path) => {
            let badge = label("file", &["kind-badge", "badge-file"]);
            badge.set_valign(gtk4::Align::Center);
            b.append(&badge);
            let p = label(path, &["typeahead-name"]);
            p.set_ellipsize(gtk4::pango::EllipsizeMode::Start);
            p.set_hexpand(true);
            b.append(&p);
        }
    }
    row.set_child(Some(&b));
    row
}

fn entry_description(entry: &Entry) -> String {
    match entry {
        Entry::Command(item) if item.kind == CompletionKind::Saved => {
            format!("Saved prompt /{}: {}", item.name, item.description)
        }
        Entry::Command(item) => {
            let hint = item.hint.as_deref().unwrap_or("");
            format!("{} {hint}: {}", item.insert_text, item.description)
        }
        Entry::File(path) => format!("File {path}"),
    }
}

/// Candidates for a `/` or `$` trigger.
pub fn items_for(
    trigger: &Trigger,
    commands: &[agent_core::event::AgentCommand],
    saved: &[CompletionItem],
    caps: &agent_core::caps::Capabilities,
) -> Vec<CompletionItem> {
    completion_items_with(builtins(), commands, saved, caps, trigger)
}

/// Returns `block` as it goes into a draft between `before` and `after`.
fn block_with_separators(before: &str, block: &str, after: &str) -> String {
    let newlines = |s: &str, from_end: bool| -> usize {
        let it: Box<dyn Iterator<Item = char>> = if from_end {
            Box::new(s.chars().rev())
        } else {
            Box::new(s.chars())
        };
        it.take_while(|c| *c == '\n').count()
    };
    let lead = if before.is_empty() {
        0
    } else {
        2usize.saturating_sub(newlines(before, true))
    };
    let trail = if after.is_empty() {
        1
    } else {
        2usize.saturating_sub(newlines(after, false))
    };
    format!("{}{block}{}", "\n".repeat(lead), "\n".repeat(trail))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn a_block_is_set_apart_by_a_blank_line() {
        assert_eq!(block_with_separators("", "B", ""), "B\n");
        assert_eq!(block_with_separators("typed", "B", ""), "\n\nB\n");
        assert_eq!(block_with_separators("typed\n", "B", ""), "\nB\n");
        assert_eq!(block_with_separators("typed\n\n", "B", ""), "B\n");
        assert_eq!(block_with_separators("typed", "B", "more"), "\n\nB\n\n");
        assert_eq!(block_with_separators("", "B", "\nmore"), "B\n");
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_send_popover_is_freed_with_its_composer() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::in_loop(|ctx| {
            let composer = Composer::new();
            let popover = composer.send_popover.downgrade();
            let button = composer.ask_several_btn.downgrade();
            let window = gtk4::Window::new();
            window.set_child(Some(composer.widget()));
            window.present();
            crate::testutil::settle(ctx);
            composer.dispose();
            assert_eq!(
                Rc::strong_count(&composer),
                1,
                "something else holds the composer"
            );
            let root = composer.widget().downgrade();
            drop(composer);
            window.destroy();
            drop(window);
            assert!(
                crate::testutil::pump_until(ctx, 5, || root.upgrade().is_none()),
                "the composer's root outlived its window"
            );
            let freed = crate::testutil::pump_until(ctx, 5, || {
                button.upgrade().is_none() && popover.upgrade().is_none()
            });
            assert!(freed, "the send popover outlived its composer's window");
        });
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_preedit_clears_on_reset_submit_and_focus_leave() {
        crate::testutil::gtk_init().expect("GTK init");
        let host = Rc::new(Host::default());
        let host_trait: Rc<dyn ComposerHost> = host.clone();
        let composer = Composer::new();
        composer.set_host(Rc::downgrade(&host_trait));
        let resets: [fn(&Composer); 3] = [
            |c| c.set_text("replacement"),
            Composer::clear,
            Composer::submit,
        ];
        for reset in resets {
            composer.set_text("draft");
            composer.view.emit_preedit_changed("入力");
            assert!(composer.preedit_active.get());
            reset(&composer);
            assert!(!composer.preedit_active.get());
        }
        assert_eq!(*host.submitted.borrow(), ["draft"]);
        composer.view.emit_preedit_changed("入力");
        assert!(composer.preedit_active.get());
        let controllers = composer.view.observe_controllers();
        let focus = (0..controllers.n_items())
            .filter_map(|i| controllers.item(i))
            .find_map(|controller| controller.downcast::<gtk4::EventControllerFocus>().ok())
            .expect("composer focus controller");
        focus.emit_by_name::<()>("leave", &[]);
        assert!(!composer.preedit_active.get());
        composer.set_text("after focus leave");
        assert_eq!(
            composer.on_key(gdk::Key::Return, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        assert_eq!(*host.submitted.borrow(), ["draft", "after focus leave"]);
        composer.dispose();
    }

    #[test]
    fn resetting_preedit_returns_keys_to_the_composer() {
        let active = Cell::new(true);
        assert!(keys_pass_to_ime(active.get(), Key::Enter));
        reset_preedit(&active);
        for key in [Key::Enter, Key::Up, Key::Down, Key::Tab, Key::Escape] {
            assert!(!keys_pass_to_ime(active.get(), key));
        }
        reset_preedit(&active);
        assert!(!active.get());
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_preedit_signal_keeps_keys_out_of_composer_actions() {
        crate::testutil::gtk_init().expect("GTK init");
        let host = Rc::new(Host::default());
        host.running.set(true);
        let host_trait: Rc<dyn ComposerHost> = host.clone();
        let composer = Composer::new();
        composer.set_host(Rc::downgrade(&host_trait));
        composer.set_text("draft");
        composer.view.emit_preedit_changed("入力");
        assert!(composer.preedit_active.get());
        for key in [
            gdk::Key::Return,
            gdk::Key::KP_Enter,
            gdk::Key::ISO_Enter,
            gdk::Key::Up,
            gdk::Key::KP_Up,
            gdk::Key::Down,
            gdk::Key::KP_Down,
            gdk::Key::Tab,
            gdk::Key::ISO_Left_Tab,
            gdk::Key::Escape,
        ] {
            for state in [
                gdk::ModifierType::empty(),
                gdk::ModifierType::SHIFT_MASK,
                gdk::ModifierType::CONTROL_MASK,
            ] {
                assert_eq!(composer.on_key(key, state), glib::Propagation::Proceed);
            }
        }
        assert!(host.submitted.borrow().is_empty());
        assert_eq!(host.interrupts.get(), 0);
        assert_eq!(composer.text(), "draft");
        composer.view.emit_preedit_changed("");
        assert!(!composer.preedit_active.get());
        assert_eq!(
            composer.on_key(gdk::Key::Return, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        assert_eq!(*host.submitted.borrow(), ["draft"]);
        assert_eq!(composer.text(), "", "a taken message leaves the box empty");
        host.refuse.set(true);
        composer.set_text(" /nope now ");
        composer.submit();
        assert_eq!(*host.submitted.borrow(), ["draft", "/nope now"]);
        assert_eq!(composer.text(), " /nope now ", "a refused one stays");
        assert!(host.all_typed.get(), "a sent message is marked as typed");
        composer.dispose();
    }

    /// A shown composer whose sent drafts stay in the box.
    struct Typing {
        ctx: glib::MainContext,
        host: Rc<Host>,
        _host: Rc<dyn ComposerHost>,
        composer: Rc<Composer>,
        window: gtk4::Window,
    }

    impl Typing {
        fn new() -> Self {
            crate::testutil::gtk_init().expect("GTK init");
            let host = Rc::new(Host::default());
            host.refuse.set(true);
            let host_trait: Rc<dyn ComposerHost> = host.clone();
            let composer = Composer::new();
            composer.set_host(Rc::downgrade(&host_trait));
            let window = gtk4::Window::new();
            window.set_child(Some(composer.widget()));
            window.present();
            composer.grab_focus();
            let ctx = glib::MainContext::default();
            crate::testutil::settle(&ctx);
            Self {
                ctx,
                host,
                _host: host_trait,
                composer,
                window,
            }
        }

        fn paste(&self, text: &str) {
            let pasted = format!("{}{text}", self.composer.text());
            self.composer.view.clipboard().set_text(text);
            self.composer.view.emit_paste_clipboard();
            let done = || self.composer.text() == pasted;
            assert!(crate::testutil::pump_until(&self.ctx, 10, done), "{text}");
        }

        /// Sends the draft, which must be `text`, and returns whether it may run.
        fn runs(&self, text: &str) -> bool {
            self.composer.press_enter();
            let sent = self.host.submitted.borrow().last().cloned();
            assert_eq!(sent.as_deref(), Some(text.trim()));
            assert_eq!(self.composer.text(), text, "the draft stays");
            self.host.may_run.get()
        }

        /// Empties the box, lets `fill` fill it, and returns whether the draft may run.
        fn case(&self, text: &str, fill: impl FnOnce(&Composer)) -> bool {
            self.composer.clear();
            fill(&self.composer);
            self.runs(text)
        }
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_a_line_runs_only_when_its_mark_and_space_were_typed() {
        let t = Typing::new();
        assert!(t.case("! ls", |c| c.type_text("! ls")));
        assert!(t.runs("! ls"), "a refused one can be sent again");
        assert!(t.case("! ls", |c| {
            c.type_text("!");
            c.type_text(" ");
            t.paste("ls");
        }));
        assert!(t.case("! ls", |c| {
            c.view.emit_preedit_changed("！");
            c.type_text("! ls");
            c.view.emit_preedit_changed("");
        }));
        assert!(!t.case("! ls", |_| t.paste("! ls")));
        assert!(!t.case("! ls", |c| {
            c.type_text("!");
            t.paste(" ls");
        }));
        assert!(!t.case("! ls", |c| {
            t.paste("!");
            c.type_text(" ls");
        }));
        assert!(!t.case("! ls", |c| {
            assert!(
                c.buffer.insert_interactive_at_cursor("! ls", true),
                "a drop"
            );
        }));
        assert!(!t.case("! ls", |c| c.set_text("! ls")), "a restored draft");
        t.window.destroy();
        t.composer.dispose();
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_what_the_app_inserts_takes_the_permission_to_run_away() {
        let t = Typing::new();
        assert!(!t.case("! printf x", |c| {
            c.type_text("!");
            c.fill("printf x");
        }));
        assert!(!t.case("! ls\n\nquoted\n", |c| {
            c.type_text("! ls");
            c.insert_block("quoted");
        }));
        *t.host.saved.borrow_mut() = Some(("rel".to_owned(), "! touch x".to_owned()));
        assert!(!t.case("! touch x", |c| {
            c.type_text("/rel");
            let entries = c.entries.borrow().clone();
            let saved = entries
                .iter()
                .position(|e| matches!(e, Entry::Command(i) if i.kind == CompletionKind::Saved));
            c.accept(saved.expect("offered"));
        }));
        t.composer.buffer.set_text("");
        t.composer.type_text("! ls");
        assert!(t.runs("! ls"), "typed again");
        t.window.destroy();
        t.composer.dispose();
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_undo_and_recall_give_no_permission_to_run() {
        let t = Typing::new();
        let undo_all = |c: &Composer| {
            while c.buffer.can_undo() {
                c.buffer.undo();
            }
        };
        let redo_all = |c: &Composer| {
            while c.buffer.can_redo() {
                c.buffer.redo();
            }
        };
        for typed in [true, false] {
            assert!(!t.case("! ls", |c| {
                match typed {
                    true => c.type_text("! ls"),
                    false => t.paste("! ls"),
                }
                undo_all(c);
                assert_eq!(c.text(), "");
                redo_all(c);
            }));
        }
        assert!(
            t.case("! ls", |c| {
                c.type_text("! ls");
                t.paste(" -l");
                c.buffer.undo();
            }),
            "the typed start was never touched"
        );
        let up = |c: &Composer| {
            let key = c.on_key(gdk::Key::Up, gdk::ModifierType::empty());
            assert_eq!(key, glib::Propagation::Stop);
        };
        t.composer.set_history(vec!["! ls".to_owned()]);
        assert!(!t.case("! ls", up), "an earlier message");
        for may_run in [true, false] {
            *t.host.queued.borrow_mut() = Some(crate::chat::PromptInput {
                may_run,
                ..crate::chat::PromptInput::text("! ls")
            });
            assert_eq!(t.case("! ls", up), may_run, "a queued one");
        }
        *t.host.queued.borrow_mut() = Some(crate::chat::PromptInput {
            may_run: true,
            ..crate::chat::PromptInput::text("! ls")
        });
        assert!(!t.case("! ls -l", |c| {
            up(c);
            c.fill("-l");
        }));
        t.window.destroy();
        t.composer.dispose();
    }

    #[test]
    fn keys_pass_through_during_preedit() {
        for key in [Key::Enter, Key::Up, Key::Down, Key::Tab, Key::Escape] {
            assert!(keys_pass_to_ime(true, key));
            assert!(!keys_pass_to_ime(false, key));
        }
        assert!(!keys_pass_to_ime(true, Key::Other));
    }

    #[derive(Default)]
    struct Host {
        running: Cell<bool>,
        refuse: Cell<bool>,
        all_typed: Cell<bool>,
        may_run: Cell<bool>,
        queued: RefCell<Option<crate::chat::PromptInput>>,
        interrupts: Cell<usize>,
        submitted: RefCell<Vec<String>>,
        saved: RefCell<Option<(String, String)>>,
        expanded_with: RefCell<Option<(String, Option<String>)>>,
        branch: RefCell<Option<std::sync::mpsc::Receiver<HeadBranch>>>,
    }

    impl ComposerHost for Host {
        fn submit(&self, text: &str) {
            self.submitted.borrow_mut().push(text.to_owned());
        }
        fn submit_input(&self, input: crate::chat::PromptInput) -> bool {
            self.submit(&input.text);
            self.all_typed.set(input.typed);
            self.may_run.set(input.may_run);
            !self.refuse.get()
        }
        fn pop_queued_input(&self) -> Option<crate::chat::PromptInput> {
            self.queued.borrow_mut().take()
        }
        fn interrupt(&self) {
            self.interrupts.set(self.interrupts.get() + 1);
        }
        fn running(&self) -> bool {
            self.running.get()
        }
        fn run_builtin(&self, _name: &str) {}
        fn command_items(&self, trigger: &Trigger) -> Vec<CompletionItem> {
            let saved: Vec<CompletionItem> = self
                .saved
                .borrow()
                .iter()
                .map(|(name, body)| {
                    agent_core::saved_prompts::completion_item(
                        &agent_core::saved_prompts::SavedPrompt {
                            name: name.clone(),
                            body: body.clone(),
                            ..Default::default()
                        },
                    )
                })
                .collect();
            items_for(
                trigger,
                &[],
                &saved,
                &agent_core::caps::Capabilities::claude(),
            )
        }
        fn request_files(&self, _query: &str) -> Option<String> {
            None
        }
        fn placeholder(&self) -> String {
            "Message Codex".to_owned()
        }
        fn expand_saved(
            &self,
            name: &str,
            draft: &str,
            selection: Option<&str>,
            branch: Option<&HeadBranch>,
        ) -> Option<Resolved> {
            *self.expanded_with.borrow_mut() =
                Some((draft.to_owned(), selection.map(str::to_owned)));
            let saved = self.saved.borrow();
            let (_, body) = saved.as_ref().filter(|(n, _)| n == name)?;
            let mut values = agent_core::saved_prompts::Values::default().with_folder("/w");
            if let Some(file) = agent_core::saved_prompts::first_file_mention(draft) {
                values = values.with_file(&file);
            }
            if let Some(HeadBranch::Branch(b)) = branch {
                values = values.with_branch(b);
            }
            Some(agent_core::saved_prompts::expand(body, &values))
        }
        fn saved_branch_reader(&self, _name: &str) -> Option<BranchReader> {
            let answer = self.branch.borrow_mut().take()?;
            Some(Box::new(move || {
                answer.recv().unwrap_or(HeadBranch::Unknown)
            }))
        }
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn accepting_a_saved_prompt_fills_the_draft_and_does_not_submit() {
        crate::testutil::gtk_init().expect("GTK init");
        let host = Rc::new(Host::default());
        *host.saved.borrow_mut() = Some((
            "review".to_owned(),
            "Review {file} in {folder} on {branch}, then {selection}".to_owned(),
        ));
        let host_trait: Rc<dyn ComposerHost> = host.clone();
        let composer = Composer::new();
        composer.set_host(Rc::downgrade(&host_trait));
        let window = gtk4::Window::new();
        window.set_child(Some(composer.widget()));
        window.present();

        composer.set_text("/rev @src/a.rs");
        let at = composer.buffer.iter_at_offset(4);
        composer.buffer.place_cursor(&at);
        let entries = composer.entries.borrow().clone();
        let index = entries
            .iter()
            .position(|e| matches!(e, Entry::Command(i) if i.kind == CompletionKind::Saved))
            .expect("the saved prompt is offered");
        assert!(entry_description(&entries[index]).starts_with("Saved prompt /review"));

        composer.accept(index);
        assert_eq!(
            composer.text(),
            "Review src/a.rs in /w on {branch}, then {selection} @src/a.rs"
        );
        assert_eq!(
            host.expanded_with
                .borrow()
                .as_ref()
                .map(|(d, _)| d.as_str()),
            Some(" @src/a.rs")
        );
        assert!(host.submitted.borrow().is_empty());
        assert_eq!(composer.selected_text().as_deref(), Some("{branch}"));
        composer.dispose();
        window.set_child(None::<&gtk4::Widget>);
        drop(composer);
        window.destroy();
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn a_late_branch_reply_is_dropped_when_the_draft_changed() {
        crate::testutil::gtk_init().expect("GTK init");
        let ctx = glib::MainContext::default();
        let host = Rc::new(Host::default());
        *host.saved.borrow_mut() = Some(("rel".to_owned(), "Notes for {branch}".to_owned()));
        let host_trait: Rc<dyn ComposerHost> = host.clone();
        let composer = Composer::new();
        composer.set_host(Rc::downgrade(&host_trait));
        let window = gtk4::Window::new();
        window.set_child(Some(composer.widget()));
        window.present();
        let choose = |composer: &Composer| {
            composer.set_text("/rel");
            let at = composer.buffer.iter_at_offset(4);
            composer.buffer.place_cursor(&at);
            let index = composer
                .entries
                .borrow()
                .iter()
                .position(|e| matches!(e, Entry::Command(i) if i.kind == CompletionKind::Saved))
                .expect("the saved prompt is offered");
            composer.accept(index);
        };

        let (send, answer) = std::sync::mpsc::channel();
        *host.branch.borrow_mut() = Some(answer);
        choose(&composer);
        assert_eq!(composer.text(), "/rel", "nothing changes before the answer");
        send.send(HeadBranch::Branch("feat/x".into()))
            .expect("send");
        assert!(crate::testutil::pump_until(&ctx, 10, || composer.text() == "Notes for feat/x"));

        let (first_send, first) = std::sync::mpsc::channel();
        *host.branch.borrow_mut() = Some(first);
        choose(&composer);
        let (second_send, second) = std::sync::mpsc::channel();
        *host.branch.borrow_mut() = Some(second);
        choose(&composer);
        assert_eq!(composer.text(), "/rel");
        first_send
            .send(HeadBranch::Branch("stale".into()))
            .expect("send");
        assert!(
            !crate::testutil::pump_until(&ctx, 1, || composer.text() != "/rel"),
            "the earlier answer is dropped"
        );
        second_send
            .send(HeadBranch::Branch("fresh".into()))
            .expect("send");
        assert!(crate::testutil::pump_until(&ctx, 10, || composer.text() == "Notes for fresh"));

        let (send, answer) = std::sync::mpsc::channel();
        *host.branch.borrow_mut() = Some(answer);
        choose(&composer);
        composer.set_text("something else");
        send.send(HeadBranch::Branch("late".into())).expect("send");
        assert!(!crate::testutil::pump_until(&ctx, 1, || composer.text() != "something else"));

        let (send, answer) = std::sync::mpsc::channel();
        *host.branch.borrow_mut() = Some(answer);
        choose(&composer);
        send.send(HeadBranch::Detached).expect("send");
        assert!(crate::testutil::pump_until(&ctx, 10, || composer.text() == "Notes for {branch}"));
        assert_eq!(composer.selected_text().as_deref(), Some("{branch}"));
        assert!(host.submitted.borrow().is_empty(), "nothing is ever sent");

        composer.dispose();
        window.set_child(None::<&gtk4::Widget>);
        drop(composer);
        window.destroy();
    }

    /// Runs on the window smoke test's GTK thread.
    pub(crate) fn stop_preserves_a_draft_and_completions_stay_in_the_field() {
        let host = Rc::new(Host::default());
        host.running.set(true);
        let host_trait: Rc<dyn ComposerHost> = host.clone();
        let composer = Composer::new();
        composer.set_host(Rc::downgrade(&host_trait));
        composer.set_running(true, None);
        composer.set_text("Keep this unfinished draft 📝");
        composer.send.emit_clicked();
        assert_eq!(host.interrupts.get(), 1, "Stop interrupts the running turn");
        assert!(
            host.submitted.borrow().is_empty(),
            "Stop never submits a draft"
        );
        assert_eq!(composer.text(), "Keep this unfinished draft 📝");

        let window = gtk4::Window::new();
        window.set_child(Some(composer.widget()));
        window.present();
        composer.grab_focus();
        composer.show_entries(
            vec![
                Entry::File("src/one.rs".into()),
                Entry::File("src/two.rs".into()),
            ],
            "@",
        );
        assert!(gtk4::test_accessible_has_property(
            &composer.view,
            gtk4::AccessibleProperty::Label
        ));
        assert!(gtk4::test_accessible_has_relation(
            &composer.view,
            gtk4::AccessibleRelation::Controls
        ));
        assert!(gtk4::test_accessible_has_relation(
            &composer.view,
            gtk4::AccessibleRelation::ActiveDescendant
        ));
        assert_eq!(
            composer.on_key(gdk::Key::Down, gdk::ModifierType::empty()),
            glib::Propagation::Stop
        );
        assert_eq!(composer.list.selected_row().map(|row| row.index()), Some(1));
        assert_eq!(
            gtk4::prelude::GtkWindowExt::focus(&window).as_ref(),
            Some(composer.view.upcast_ref::<gtk4::Widget>())
        );
        composer.close_popup();
        assert!(!gtk4::test_accessible_has_relation(
            &composer.view,
            gtk4::AccessibleRelation::ActiveDescendant
        ));
        composer.dispose();
        window.set_child(None::<&gtk4::Widget>);
        drop(composer);
        window.destroy();
    }
}
