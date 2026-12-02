//! Read-only "Activity" summary widget for a chat thread, drawn from [`Activity`].

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use agent_core::activity::{
    Activity, FileUse, McpServerUse, Step, StepSort, StepStatus, TrackState,
};
use gtk4::glib;
use gtk4::prelude::*;

use super::activity_map::{draw_mark, mark_of, sort_chip, sort_colour, sort_glyph};

const TABLE_ROW_CAP: usize = 500;
const FILES_FOLDER_CAP: usize = 12;
const MCP_NAMED_TOOLS_CAP: usize = 8;
const TIMELINE_LANE_HEIGHT: i32 = 22;
const TIMELINE_LABEL_WIDTH: f64 = 84.0;
const STRIP_BAR_HEIGHT: i32 = 10;

/// Read-only summary of what a thread and its branches did.
pub(super) struct ActivitySummary {
    pub root: gtk4::Box,
    activity: Rc<RefCell<Activity>>,
    last_revision: Cell<Option<u64>>,
    table_dirty: Cell<bool>,
    show_all_folders: Cell<bool>,
    empty_label: gtk4::Label,
    content_box: gtk4::Box,
    strip_box: gtk4::Box,
    stack: gtk4::Stack,
    branches_list: gtk4::ListBox,
    timeline_area: gtk4::DrawingArea,
    timeline_empty: gtk4::Label,
    search_entry: gtk4::SearchEntry,
    failures_only: gtk4::CheckButton,
    table_list: gtk4::ListBox,
    table_cap_label: gtk4::Label,
    table_empty: gtk4::Label,
    files_box: gtk4::Box,
    mcp_box: gtk4::Box,
    drawing_areas: RefCell<Vec<gtk4::DrawingArea>>,
    timeline_cached: RefCell<TimelineLayout>,
    style_handler: RefCell<Option<glib::SignalHandlerId>>,
}

impl ActivitySummary {
    pub(super) fn new(activity: Rc<RefCell<Activity>>) -> Rc<Self> {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(0)
            .vexpand(true)
            .hexpand(true)
            .accessible_role(gtk4::AccessibleRole::Region)
            .build();
        root.update_property(&[gtk4::accessible::Property::Label("Activity")]);

        let scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .vexpand(true)
            .hexpand(true)
            .build();
        root.append(&scroll);

        let outer = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .vexpand(true)
            .hexpand(true)
            .build();
        scroll.set_child(Some(&outer));

        let empty_label = gtk4::Label::builder()
            .label("Nothing has happened in this thread yet.")
            .halign(gtk4::Align::Center)
            .valign(gtk4::Align::Center)
            .vexpand(true)
            .hexpand(true)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();
        outer.append(&empty_label);

        let content_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(12)
            .vexpand(true)
            .hexpand(true)
            .visible(false)
            .build();
        outer.append(&content_box);

        let strip_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .build();
        content_box.append(&strip_box);

        let stack = gtk4::Stack::builder().vexpand(true).hexpand(true).build();
        let switcher = gtk4::StackSwitcher::builder()
            .stack(&stack)
            .halign(gtk4::Align::Start)
            .build();
        content_box.append(&switcher);
        content_box.append(&stack);

        // 1. Branches
        let branches_list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        branches_list.update_property(&[gtk4::accessible::Property::Label("Branches")]);
        stack.add_titled(&branches_list, Some("branches"), "Branches");

        // 2. Timeline
        let timeline_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .build();
        let timeline_empty = gtk4::Label::builder()
            .label("No steps yet.")
            .halign(gtk4::Align::Start)
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        let timeline_area = gtk4::DrawingArea::builder()
            .hexpand(true)
            .content_height(TIMELINE_LANE_HEIGHT)
            .build();
        timeline_box.append(&timeline_empty);
        timeline_box.append(&timeline_area);
        stack.add_titled(&timeline_box, Some("timeline"), "Timeline");

        // 3. Table
        let table_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .build();
        let controls = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .build();
        let search_entry = gtk4::SearchEntry::builder()
            .hexpand(true)
            .placeholder_text("Filter steps…")
            .build();
        search_entry.update_property(&[gtk4::accessible::Property::Label("Filter steps")]);
        let failures_only = gtk4::CheckButton::with_label("Failures and waits only");
        controls.append(&search_entry);
        controls.append(&failures_only);
        table_box.append(&controls);

        let table_list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        table_list.update_property(&[gtk4::accessible::Property::Label("Steps")]);
        let table_empty = gtk4::Label::builder()
            .label("No matching steps.")
            .halign(gtk4::Align::Start)
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        let table_cap_label = gtk4::Label::builder()
            .halign(gtk4::Align::Start)
            .wrap(true)
            .css_classes(["dim-label", "caption"])
            .visible(false)
            .build();
        table_box.append(&table_list);
        table_box.append(&table_empty);
        table_box.append(&table_cap_label);
        stack.add_titled(&table_box, Some("table"), "Table");

        // 4. Files
        let files_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(6)
            .build();
        stack.add_titled(&files_box, Some("files"), "Files");

        // 5. MCP
        let mcp_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .build();
        stack.add_titled(&mcp_box, Some("mcp"), "MCP");

        let this = Rc::new(Self {
            root: root.clone(),
            activity,
            last_revision: Cell::new(None),
            table_dirty: Cell::new(true),
            show_all_folders: Cell::new(false),
            empty_label,
            content_box,
            strip_box,
            stack: stack.clone(),
            branches_list,
            timeline_area: timeline_area.clone(),
            timeline_empty,
            search_entry: search_entry.clone(),
            failures_only: failures_only.clone(),
            table_list,
            table_cap_label,
            table_empty,
            files_box,
            mcp_box,
            drawing_areas: RefCell::new(Vec::new()),
            timeline_cached: RefCell::new(TimelineLayout {
                lanes: Vec::new(),
                ticks: Vec::new(),
            }),
            style_handler: RefCell::new(None),
        });

        timeline_area.set_draw_func(glib::clone!(
            #[weak]
            this,
            move |area, cr, w, h| {
                this.draw_timeline(area, cr, f64::from(w), f64::from(h));
            }
        ));

        stack.connect_visible_child_name_notify(glib::clone!(
            #[weak]
            this,
            move |s| {
                if s.visible_child_name().as_deref() == Some("table") && this.table_dirty.get() {
                    this.rebuild_table();
                }
            }
        ));

        search_entry.connect_search_changed(glib::clone!(
            #[weak]
            this,
            move |_| {
                this.on_table_filter_changed();
            }
        ));

        failures_only.connect_toggled(glib::clone!(
            #[weak]
            this,
            move |_| {
                this.on_table_filter_changed();
            }
        ));

        if adw::is_initialized() {
            let id = adw::StyleManager::default().connect_dark_notify(glib::clone!(
                #[weak]
                this,
                move |_| {
                    this.timeline_area.queue_draw();
                    for area in this.drawing_areas.borrow().iter() {
                        area.queue_draw();
                    }
                }
            ));
            *this.style_handler.borrow_mut() = Some(id);
            root.connect_destroy(glib::clone!(
                #[weak]
                this,
                move |_| {
                    if let Some(id) = this.style_handler.borrow_mut().take() {
                        if adw::is_initialized() {
                            adw::StyleManager::default().disconnect(id);
                        }
                    }
                }
            ));
        }

        this.refresh();
        this
    }

    /// Redraw from the fold; cheap no-op when `activity.shape` is unchanged since the last refresh.
    pub(super) fn refresh(self: &Rc<Self>) {
        let rev = self.activity.borrow().shape;
        if self.last_revision.get() == Some(rev) {
            return;
        }
        self.last_revision.set(Some(rev));

        let is_empty = {
            let act = self.activity.borrow();
            act.steps.is_empty() && act.turn == 0
        };

        self.empty_label.set_visible(is_empty);
        self.content_box.set_visible(!is_empty);
        if is_empty {
            self.table_dirty.set(false);
            return;
        }

        self.rebuild_strip();
        self.rebuild_branches();
        self.rebuild_timeline();
        if self.stack.visible_child_name().as_deref() == Some("table") {
            self.rebuild_table();
        } else {
            self.table_dirty.set(true);
        }
        self.rebuild_files();
        self.rebuild_mcp();
    }

    fn on_table_filter_changed(&self) {
        if self.stack.visible_child_name().as_deref() == Some("table") {
            self.rebuild_table();
        } else {
            self.table_dirty.set(true);
        }
    }

    fn rebuild_strip(&self) {
        clear_box(&self.strip_box);
        self.drawing_areas.borrow_mut().clear();

        let entries = {
            let act = self.activity.borrow();
            turn_strip_entries(&act.turn_counts())
        };

        for entry in entries {
            let row = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(2)
                .tooltip_text(&entry.tooltip)
                .build();

            let label = gtk4::Label::builder()
                .label(&entry.label)
                .halign(gtk4::Align::Start)
                .css_classes(["caption"])
                .build();
            row.append(&label);

            let area = gtk4::DrawingArea::builder()
                .hexpand(true)
                .content_height(STRIP_BAR_HEIGHT)
                .build();
            area.update_property(&[gtk4::accessible::Property::Label(&format!(
                "{}: {}",
                entry.label, entry.tooltip
            ))]);

            let counts = entry.counts;
            let total = entry.total;
            area.set_draw_func(move |area, cr, w, h| {
                draw_strip_bar(area, cr, f64::from(w), f64::from(h), &counts, total);
            });

            self.drawing_areas.borrow_mut().push(area.clone());
            row.append(&area);
            let chips = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(8)
                .accessible_role(gtk4::AccessibleRole::Presentation)
                .build();
            for sort in StepSort::ALL {
                let n = entry.counts[sort.index()];
                if n > 0 {
                    chips.append(&sort_chip(sort, n));
                }
            }
            row.append(&chips);
            self.strip_box.append(&row);
        }
    }

    fn rebuild_branches(&self) {
        clear_listbox(&self.branches_list);

        let act = self.activity.borrow();
        for track in &act.tracks {
            let row_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(2)
                .margin_top(6)
                .margin_bottom(6)
                .margin_start(8)
                .margin_end(8)
                .build();

            let top = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(8)
                .build();

            let title_text = match &track.agent {
                Some(agent) => format!("{} ({agent})", track.label),
                None => track.label.clone(),
            };
            let title = gtk4::Label::builder()
                .label(&title_text)
                .halign(gtk4::Align::Start)
                .hexpand(true)
                .css_classes(["heading"])
                .build();
            top.append(&title);

            let outcome = track_outcome(track.state);
            let outcome_label = gtk4::Label::builder()
                .label(&outcome)
                .halign(gtk4::Align::End)
                .css_classes(["dim-label", "caption"])
                .build();
            top.append(&outcome_label);
            row_box.append(&top);

            if let Some(name) = &track.name {
                let name_label = gtk4::Label::builder()
                    .label(name)
                    .halign(gtk4::Align::Start)
                    .wrap(true)
                    .wrap_mode(gtk4::pango::WrapMode::WordChar)
                    .css_classes(["dim-label"])
                    .build();
                row_box.append(&name_label);
            }

            let stats_text = format_track_stats(track.steps, track.failures);
            let stats_label = gtk4::Label::builder()
                .label(&stats_text)
                .halign(gtk4::Align::Start)
                .css_classes(["dim-label", "caption"])
                .build();
            row_box.append(&stats_label);

            let row = gtk4::ListBoxRow::builder()
                .activatable(false)
                .selectable(false)
                .child(&row_box)
                .build();
            self.branches_list.append(&row);
        }
    }

    fn rebuild_timeline(&self) {
        let layout = timeline_layout(&self.activity.borrow().steps);
        let has_steps = !layout.lanes.is_empty();
        self.timeline_empty.set_visible(!has_steps);
        self.timeline_area.set_visible(has_steps);

        let font_px = timeline_font_px(&self.timeline_area);
        let lane_h = (font_px * 1.8).round().max(f64::from(TIMELINE_LANE_HEIGHT)) as i32;
        let height = (layout.lanes.len() as i32 * lane_h).max(lane_h);
        self.timeline_area.set_content_height(height);
        let a11y = timeline_accessible_label(&layout.lanes);
        self.timeline_area
            .update_property(&[gtk4::accessible::Property::Label(&a11y)]);
        *self.timeline_cached.borrow_mut() = layout;
        self.timeline_area.queue_draw();
    }

    fn draw_timeline(
        &self,
        area: &gtk4::DrawingArea,
        cr: &gtk4::cairo::Context,
        width: f64,
        _height: f64,
    ) {
        let layout = self.timeline_cached.borrow();
        if layout.lanes.is_empty() {
            return;
        }

        let fg = area.color();
        let font_px = timeline_font_px(area);
        let lane_h = (font_px * 1.8).round().max(f64::from(TIMELINE_LANE_HEIGHT));
        let label_w = (font_px * 7.6 + 16.0).max(TIMELINE_LABEL_WIDTH);
        let plot_left = label_w.min(width * 0.4);
        let plot_width = (width - plot_left - 4.0).max(1.0);

        cr.select_font_face(
            "Sans",
            gtk4::cairo::FontSlant::Normal,
            gtk4::cairo::FontWeight::Normal,
        );
        cr.set_font_size(font_px);

        for (lane_idx, (sort, _count)) in layout.lanes.iter().enumerate() {
            let y = lane_idx as f64 * lane_h;

            // Subtle separator between lanes.
            if lane_idx > 0 {
                cr.set_source_rgba(
                    f64::from(fg.red()),
                    f64::from(fg.green()),
                    f64::from(fg.blue()),
                    0.08,
                );
                cr.rectangle(0.0, y, width, 1.0);
                let _ = cr.fill();
            }

            // Lane label at left, after its sort's mark (the Map's dot shape and colour).
            let (r, g, b) = sort_colour(*sort);
            cr.set_source_rgb(r, g, b);
            draw_mark(cr, mark_of(Some(*sort)), 9.0, y + lane_h / 2.0, 4.0);
            cr.set_source_rgba(
                f64::from(fg.red()),
                f64::from(fg.green()),
                f64::from(fg.blue()),
                0.85,
            );
            cr.move_to(20.0, y + lane_h * 0.72);
            let _ = cr.show_text(sort_lane_label(*sort));
        }

        // Draw ticks/bars.
        let bar_pad = 4.0;
        let bar_h = (lane_h - bar_pad * 2.0).max(4.0);
        for tick in &layout.ticks {
            let y = tick.lane_idx as f64 * lane_h + bar_pad;
            let x = plot_left + tick.x_frac * plot_width;
            let w = (tick.w_frac * plot_width).max(3.0);
            let (r, g, b) = sort_colour(tick.sort);
            cr.set_source_rgba(r, g, b, if tick.failed { 1.0 } else { 0.85 });
            cr.rectangle(x, y, w, bar_h);
            let _ = cr.fill();

            if tick.failed {
                cr.set_source_rgba(
                    f64::from(fg.red()),
                    f64::from(fg.green()),
                    f64::from(fg.blue()),
                    0.9,
                );
                cr.set_line_width(1.0);
                cr.rectangle(x, y, w, bar_h);
                let _ = cr.stroke();
            }
        }
    }

    fn rebuild_table(&self) {
        self.table_dirty.set(false);
        clear_listbox(&self.table_list);

        let query = self.search_entry.text();
        let failures_only = self.failures_only.is_active();
        let (rows, total) = {
            let act = self.activity.borrow();
            table_rows(&act, query.as_str(), failures_only)
        };

        let is_empty = rows.is_empty();
        self.table_list.set_visible(!is_empty);
        self.table_empty.set_visible(is_empty);

        for item in &rows {
            let row_box = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(8)
                .margin_top(6)
                .margin_bottom(6)
                .margin_start(8)
                .margin_end(8)
                .build();

            let track_label = gtk4::Label::builder()
                .label(&item.track_label)
                .halign(gtk4::Align::Start)
                .css_classes(["dim-label", "caption"])
                .build();
            let title_label = gtk4::Label::builder()
                .label(&item.title)
                .halign(gtk4::Align::Start)
                .hexpand(true)
                .wrap(true)
                .wrap_mode(gtk4::pango::WrapMode::WordChar)
                .build();
            let status_classes: &[&str] = if item.failed {
                &["error", "caption"]
            } else {
                &["dim-label", "caption"]
            };
            let status_label = gtk4::Label::builder()
                .label(&item.status)
                .halign(gtk4::Align::End)
                .css_classes(status_classes)
                .build();

            let glyph = match item.sort {
                Some(sort) => sort_glyph(sort),
                None => gtk4::Image::builder()
                    .icon_name("at-dialog-question-symbolic")
                    .tooltip_text("Request for you")
                    .accessible_role(gtk4::AccessibleRole::Presentation)
                    .build(),
            };
            row_box.append(&glyph);
            row_box.append(&track_label);
            row_box.append(&title_label);
            row_box.append(&status_label);

            let row = gtk4::ListBoxRow::builder()
                .activatable(false)
                .selectable(false)
                .child(&row_box)
                .build();
            self.table_list.append(&row);
        }

        if total > TABLE_ROW_CAP {
            self.table_cap_label.set_label(&format!(
                "Showing {TABLE_ROW_CAP} of {total}; narrow the search to see the rest."
            ));
            self.table_cap_label.set_visible(true);
        } else {
            self.table_cap_label.set_visible(false);
        }
    }

    fn rebuild_files(self: &Rc<Self>) {
        clear_box(&self.files_box);

        let footprint = self.activity.borrow().footprint();
        if footprint.folders.is_empty() && footprint.unreported == 0 {
            let empty = gtk4::Label::builder()
                .label("No files read or changed yet.")
                .halign(gtk4::Align::Start)
                .css_classes(["dim-label"])
                .build();
            self.files_box.append(&empty);
            return;
        }

        let show_all = self.show_all_folders.get();
        let limit = if show_all {
            footprint.folders.len()
        } else {
            FILES_FOLDER_CAP.min(footprint.folders.len())
        };

        for folder in &footprint.folders[..limit] {
            let expander = gtk4::Expander::builder()
                .label(format!("{} · {}", folder.folder, folder.total()))
                .build();
            let list = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(4)
                .margin_top(4)
                .margin_bottom(4)
                .margin_start(16)
                .build();
            for (name, file_use) in &folder.files {
                let lbl = gtk4::Label::builder()
                    .halign(gtk4::Align::Start)
                    .wrap(true)
                    .wrap_mode(gtk4::pango::WrapMode::WordChar)
                    .build();
                let markup = format_file_row_markup(name, *file_use);
                lbl.set_markup(&markup);
                list.append(&lbl);
            }
            expander.set_child(Some(&list));
            self.files_box.append(&expander);
        }

        if !show_all && footprint.folders.len() > FILES_FOLDER_CAP {
            let remaining = footprint.folders.len() - FILES_FOLDER_CAP;
            let btn = gtk4::Button::builder()
                .label(format!("Show {remaining} more"))
                .halign(gtk4::Align::Start)
                .build();
            let this = self;
            btn.connect_clicked(glib::clone!(
                #[weak]
                this,
                move |_| {
                    this.show_all_folders.set(true);
                    this.rebuild_files();
                }
            ));
            self.files_box.append(&btn);
        }

        if footprint.unreported > 0 {
            let noun = if footprint.unreported == 1 {
                "read or edit"
            } else {
                "reads or edits"
            };
            let caption = gtk4::Label::builder()
                .label(format!(
                    "{} {noun} named no file (not reported by the agent).",
                    footprint.unreported
                ))
                .halign(gtk4::Align::Start)
                .wrap(true)
                .css_classes(["dim-label", "caption"])
                .build();
            self.files_box.append(&caption);
        }
    }

    fn rebuild_mcp(&self) {
        clear_box(&self.mcp_box);

        let servers = self.activity.borrow().mcp_usage();
        let groups = group_mcp_usage(&servers, MCP_NAMED_TOOLS_CAP);
        if groups.is_empty() {
            let empty = gtk4::Label::builder()
                .label("No MCP tools used yet.")
                .halign(gtk4::Align::Start)
                .css_classes(["dim-label"])
                .build();
            self.mcp_box.append(&empty);
            return;
        }

        for group in groups {
            let box_ = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Vertical)
                .spacing(4)
                .build();
            let heading = gtk4::Label::builder()
                .label(&group.heading)
                .halign(gtk4::Align::Start)
                .css_classes(["heading"])
                .build();
            let heading_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            heading_row.append(&sort_glyph(StepSort::Mcp));
            heading_row.append(&heading);
            box_.append(&heading_row);

            for line in &group.lines {
                let lbl = gtk4::Label::builder()
                    .label(line)
                    .halign(gtk4::Align::Start)
                    .margin_start(12)
                    .wrap(true)
                    .wrap_mode(gtk4::pango::WrapMode::WordChar)
                    .css_classes(["dim-label"])
                    .build();
                box_.append(&lbl);
            }
            self.mcp_box.append(&box_);
        }
    }
}

fn timeline_font_px(area: &gtk4::DrawingArea) -> f64 {
    let desc = area.pango_context().font_description();
    let size = desc
        .map(|d| f64::from(d.size()) / f64::from(gtk4::pango::SCALE))
        .filter(|&s| s > 0.0)
        .unwrap_or(11.0);
    size.clamp(8.0, 36.0)
}

fn clear_box(b: &gtk4::Box) {
    while let Some(child) = b.first_child() {
        b.remove(&child);
    }
}

fn clear_listbox(list: &gtk4::ListBox) {
    while let Some(row) = list.first_child() {
        list.remove(&row);
    }
}

fn draw_strip_bar(
    area: &gtk4::DrawingArea,
    cr: &gtk4::cairo::Context,
    width: f64,
    height: f64,
    counts: &[usize; 8],
    total: usize,
) {
    if total == 0 {
        let fg = area.color();
        cr.set_source_rgba(
            f64::from(fg.red()),
            f64::from(fg.green()),
            f64::from(fg.blue()),
            0.12,
        );
        cr.rectangle(0.0, 0.0, width, height);
        let _ = cr.fill();
        return;
    }

    let mut x = 0.0;
    for sort in StepSort::ALL {
        let count = counts[sort.index()];
        if count == 0 {
            continue;
        }
        let w = (count as f64 / total as f64) * width;
        let (r, g, b) = sort_colour(sort);
        cr.set_source_rgb(r, g, b);
        cr.rectangle(x, 0.0, w, height);
        let _ = cr.fill();
        x += w;
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (tested below without GTK)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct TurnStripEntry {
    turn: usize,
    counts: [usize; 8],
    total: usize,
    label: String,
    tooltip: String,
}

fn turn_strip_entries(turn_counts: &[[usize; 8]]) -> Vec<TurnStripEntry> {
    let mut out = Vec::new();
    for (idx, counts) in turn_counts.iter().enumerate() {
        let total: usize = counts.iter().sum();
        if idx == 0 && total == 0 {
            continue;
        }
        let label = format!(
            "Turn {idx} · {total} {}",
            if total == 1 { "action" } else { "actions" }
        );
        let parts: Vec<String> = StepSort::ALL
            .iter()
            .filter(|s| counts[s.index()] > 0)
            .map(|s| s.noun(counts[s.index()]))
            .collect();
        let tooltip = if parts.is_empty() {
            "No actions".to_owned()
        } else {
            parts.join(", ")
        };
        out.push(TurnStripEntry {
            turn: idx,
            counts: *counts,
            total,
            label,
            tooltip,
        });
    }
    out
}

fn sort_lane_label(sort: StepSort) -> &'static str {
    match sort {
        StepSort::Read => "Read",
        StepSort::Search => "Search",
        StepSort::Edit => "Edit",
        StepSort::Command => "Command",
        StepSort::Mcp => "MCP",
        StepSort::Web => "Web",
        StepSort::Agent => "Sub-agent",
        StepSort::Other => "Other",
    }
}

fn track_outcome(state: TrackState) -> String {
    match state {
        TrackState::Running => "Running".to_owned(),
        TrackState::Joined(how) => format!("came back {}", how.label()),
        TrackState::Uncollected => "not collected yet".to_owned(),
        TrackState::Ended(how) => how.label().to_owned(),
    }
}

fn format_track_stats(steps: usize, failures: usize) -> String {
    let step_word = if steps == 1 { "step" } else { "steps" };
    if failures > 0 {
        format!("{steps} {step_word} · {failures} failed")
    } else {
        format!("{steps} {step_word}")
    }
}

#[derive(Debug, Clone, PartialEq)]
struct TimelineTick {
    lane_idx: usize,
    sort: StepSort,
    x_frac: f64,
    w_frac: f64,
    failed: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct TimelineLayout {
    lanes: Vec<(StepSort, usize)>,
    ticks: Vec<TimelineTick>,
}

fn timeline_layout(steps: &[Step]) -> TimelineLayout {
    let mut counts = [0usize; 8];
    for s in steps {
        counts[s.sort.index()] += 1;
    }

    let mut lanes = Vec::new();
    let mut lane_of = [None::<usize>; 8];
    for sort in StepSort::ALL {
        let count = counts[sort.index()];
        if count > 0 {
            lane_of[sort.index()] = Some(lanes.len());
            lanes.push((sort, count));
        }
    }

    if steps.is_empty() {
        return TimelineLayout {
            lanes,
            ticks: Vec::new(),
        };
    }

    let all_timed = steps.iter().all(|s| s.started.is_some());
    let (min_t, span) = if all_timed {
        let min_t = steps.iter().filter_map(|s| s.started).min().unwrap_or(0);
        let max_t = steps
            .iter()
            .filter_map(|s| s.ended.or(s.started))
            .max()
            .unwrap_or(min_t);
        (min_t, max_t.saturating_sub(min_t))
    } else {
        (0, 0)
    };

    let use_time = all_timed && span > 0;
    let total_f = steps.len() as f64;
    let mut ticks = Vec::with_capacity(steps.len());

    for (idx, step) in steps.iter().enumerate() {
        let Some(lane_idx) = lane_of[step.sort.index()] else {
            continue;
        };
        let (x_frac, w_frac) = if use_time {
            let start = step.started.unwrap_or(min_t);
            let end = step.ended.unwrap_or(start).max(start);
            let x = (start.saturating_sub(min_t)) as f64 / span as f64;
            let w = (end.saturating_sub(start)) as f64 / span as f64;
            (x.clamp(0.0, 1.0), w.clamp(0.0, 1.0))
        } else {
            (idx as f64 / total_f, 1.0 / total_f)
        };
        ticks.push(TimelineTick {
            lane_idx,
            sort: step.sort,
            x_frac,
            w_frac,
            failed: step.status.failed() || step.status == StepStatus::Interrupted,
        });
    }

    TimelineLayout { lanes, ticks }
}

fn timeline_accessible_label(lanes: &[(StepSort, usize)]) -> String {
    if lanes.is_empty() {
        return "Timeline: no steps yet".to_owned();
    }
    let parts: Vec<String> = lanes
        .iter()
        .map(|(sort, count)| sort.noun(*count))
        .collect();
    format!("Timeline: {}", parts.join(", "))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableRow {
    /// The step's sort; `None` for a request waiting on the user.
    sort: Option<StepSort>,
    track_label: String,
    title: String,
    status: String,
    failed: bool,
}

fn step_status_label(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Running => "Running",
        StepStatus::Completed => "Completed",
        StepStatus::Failed => "Failed",
        StepStatus::Declined => "Declined",
        StepStatus::Interrupted => "Interrupted",
    }
}

fn matches_query(q_lower: &str, track_label: &str, title: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    track_label.to_lowercase().contains(q_lower) || title.to_lowercase().contains(q_lower)
}

fn table_rows(activity: &Activity, query: &str, failures_only: bool) -> (Vec<TableRow>, usize) {
    let q_lower = query.trim().to_lowercase();
    let mut rows = Vec::new();
    let mut total = 0usize;
    let track_of = |id: usize| activity.tracks.get(id).map_or("Main", |t| t.label.as_str());

    for step in &activity.steps {
        let is_fail = step.status.failed() || step.status == StepStatus::Interrupted;
        if failures_only && !is_fail {
            continue;
        }
        let track_label = track_of(step.track);
        if !matches_query(&q_lower, track_label, &step.title) {
            continue;
        }
        total += 1;
        if rows.len() < TABLE_ROW_CAP {
            rows.push(TableRow {
                sort: Some(step.sort),
                track_label: track_label.to_owned(),
                title: step.title.clone(),
                status: step_status_label(step.status).to_owned(),
                failed: is_fail,
            });
        }
    }

    for need in &activity.needs {
        if failures_only && !need.open {
            continue;
        }
        let track_label = track_of(need.track);
        if !matches_query(&q_lower, track_label, &need.title) {
            continue;
        }
        total += 1;
        if rows.len() < TABLE_ROW_CAP {
            rows.push(TableRow {
                sort: None,
                track_label: track_label.to_owned(),
                title: need.title.clone(),
                status: if need.open {
                    "Waiting".to_owned()
                } else {
                    "Resolved".to_owned()
                },
                failed: need.open,
            });
        }
    }

    (rows, total)
}

fn format_file_counts(u: FileUse) -> String {
    let mut parts = Vec::new();
    if u.read > 0 {
        parts.push(format!(
            "{} {}",
            u.read,
            if u.read == 1 { "read" } else { "reads" }
        ));
    }
    if u.changed > 0 {
        parts.push(format!(
            "{} {}",
            u.changed,
            if u.changed == 1 { "change" } else { "changes" }
        ));
    }
    parts.join(", ")
}

fn format_file_row_markup(name: &str, u: FileUse) -> String {
    let escaped = glib::markup_escape_text(name);
    let counts = format_file_counts(u);
    if u.changed > 0 {
        format!("<b>{escaped}</b> · {counts}")
    } else {
        format!("{escaped} · {counts}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct McpServerGroup {
    heading: String,
    lines: Vec<String>,
}

fn call_word(n: usize) -> &'static str {
    if n == 1 {
        "call"
    } else {
        "calls"
    }
}

fn failed_suffix(failed: usize) -> String {
    if failed > 0 {
        format!(" · {failed} failed")
    } else {
        String::new()
    }
}

fn group_mcp_usage(servers: &[McpServerUse], max_named: usize) -> Vec<McpServerGroup> {
    let mut ranked: Vec<(usize, usize, usize, &str, &str)> = Vec::new();
    for (si, s) in servers.iter().enumerate() {
        for (ti, t) in s.tools.iter().enumerate() {
            ranked.push((t.calls, si, ti, s.server.as_str(), t.tool.as_str()));
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.3.cmp(b.3)).then(a.4.cmp(b.4)));

    let top: HashSet<(usize, usize)> = ranked
        .into_iter()
        .take(max_named)
        .map(|(_, si, ti, _, _)| (si, ti))
        .collect();

    servers
        .iter()
        .enumerate()
        .map(|(si, s)| {
            let total_calls = s.calls();
            let total_failed: usize = s.tools.iter().map(|t| t.failed).sum();
            let heading = format!(
                "{} · {} {}{}",
                s.server,
                total_calls,
                call_word(total_calls),
                failed_suffix(total_failed)
            );
            let mut lines = Vec::new();
            let mut other_calls = 0usize;
            let mut other_failed = 0usize;

            for (ti, t) in s.tools.iter().enumerate() {
                if top.contains(&(si, ti)) {
                    lines.push(format!(
                        "{} · {} {}{}",
                        t.tool,
                        t.calls,
                        call_word(t.calls),
                        failed_suffix(t.failed)
                    ));
                } else {
                    other_calls += t.calls;
                    other_failed += t.failed;
                }
            }
            if other_calls > 0 {
                lines.push(format!(
                    "other tools · {} {}{}",
                    other_calls,
                    call_word(other_calls),
                    failed_suffix(other_failed)
                ));
            }
            McpServerGroup { heading, lines }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::activity::{EndKind, JoinKind, Target};
    use agent_core::event::{Envelope, Event, ItemKind, ItemStatus, QuestionSource};
    use serde_json::json;

    fn make_step(
        sort: StepSort,
        started: Option<u64>,
        ended: Option<u64>,
        status: StepStatus,
    ) -> Step {
        Step {
            track: 0,
            item: "i1".to_owned(),
            sort,
            title: "step".to_owned(),
            target: Target::None,
            status,
            started,
            ended,
            turn: 1,
        }
    }

    /// The Activity tab shows each kind of action by its coloured glyph: a chip per kind under
    /// each turn's bar, a glyph on each step of the table, and the MCP glyph on each server.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_the_activity_tab_shows_each_kind_by_its_glyph() {
        let ctx = crate::testutil::native_init();
        let mut a = Activity::new();
        a.apply_root(
            &Envelope::new(Event::ItemStarted {
                kind: ItemKind::UserMessage,
                title: String::new(),
                input: None,
                parent: None,
            })
            .item("u"),
            None,
        );
        for (id, kind, title, input) in [
            (
                "r1",
                ItemKind::FileRead,
                "Read",
                json!({"file_path": "src/a.rs"}),
            ),
            (
                "e1",
                ItemKind::FileChange,
                "Edit",
                json!({"file_path": "src/a.rs", "old_string": "a", "new_string": "b"}),
            ),
            (
                "c1",
                ItemKind::Command,
                "Bash",
                json!({"command": "cargo test"}),
            ),
            ("m1", ItemKind::McpTool, "mcp__github__get_issue", json!({})),
        ] {
            a.apply_root(
                &Envelope::new(Event::ItemStarted {
                    kind,
                    title: title.to_owned(),
                    input: Some(input),
                    parent: None,
                })
                .item(id),
                None,
            );
            a.apply_root(
                &Envelope::new(Event::ItemCompleted {
                    status: ItemStatus::Completed,
                    output: None,
                    error: None,
                })
                .item(id),
                None,
            );
        }
        let summary = ActivitySummary::new(Rc::new(RefCell::new(a)));
        summary.stack.set_visible_child_name("table");
        summary.rebuild_table();
        let window = gtk4::Window::new();
        window.set_default_size(420, 900);
        window.set_child(Some(&summary.root));
        window.present();
        crate::testutil::settle(&ctx);
        let classes: HashSet<String> =
            crate::testutil::find_all::<gtk4::Image>(&summary.root.clone().upcast())
                .iter()
                .flat_map(|i| i.css_classes())
                .map(|c| c.to_string())
                .collect();
        for sort in [
            StepSort::Read,
            StepSort::Edit,
            StepSort::Command,
            StepSort::Mcp,
        ] {
            assert!(
                classes.contains(crate::palette::kind_class(sort)),
                "{sort:?}: {classes:?}"
            );
        }
        crate::testutil::capture_window(&window, "activity-tab-sorts");
        crate::palette::apply(
            crate::config::ThemeChoice::AgentTerminalLight,
            crate::config::ThemePair::default(),
        );
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(&window, "activity-tab-sorts-light");
        window.destroy();
    }

    #[test]
    fn turn_strip_skips_empty_zero_and_formats_counts() {
        let mut t0 = [0usize; 8];
        let mut t1 = [0usize; 8];
        t1[StepSort::Read.index()] = 2;
        t1[StepSort::Edit.index()] = 1;
        let entries = turn_strip_entries(&[t0, t1]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].turn, 1);
        assert_eq!(entries[0].label, "Turn 1 · 3 actions");
        assert_eq!(entries[0].tooltip, "2 reads, 1 edit");

        t0[StepSort::Command.index()] = 1;
        let entries_with_zero = turn_strip_entries(&[t0, t1]);
        assert_eq!(entries_with_zero.len(), 2);
        assert_eq!(entries_with_zero[0].label, "Turn 0 · 1 action");
        assert_eq!(entries_with_zero[0].tooltip, "1 command");
    }

    #[test]
    fn track_outcome_formats_all_states() {
        assert_eq!(track_outcome(TrackState::Running), "Running");
        assert_eq!(
            track_outcome(TrackState::Joined(JoinKind::Wait)),
            "came back by waiting"
        );
        assert_eq!(
            track_outcome(TrackState::Joined(JoinKind::Returned)),
            "came back with its result"
        );
        assert_eq!(track_outcome(TrackState::Uncollected), "not collected yet");
        assert_eq!(track_outcome(TrackState::Ended(EndKind::Failed)), "Failed");
        assert_eq!(
            track_outcome(TrackState::Ended(EndKind::Stopped)),
            "Stopped"
        );
    }

    #[test]
    fn timeline_uses_times_when_all_present_and_ordinal_otherwise() {
        let timed = vec![
            make_step(StepSort::Read, Some(100), Some(150), StepStatus::Completed),
            make_step(StepSort::Edit, Some(150), Some(200), StepStatus::Failed),
        ];
        let layout = timeline_layout(&timed);
        assert_eq!(layout.lanes, vec![(StepSort::Read, 1), (StepSort::Edit, 1)]);
        assert!((layout.ticks[0].x_frac - 0.0).abs() < 1e-9);
        assert!((layout.ticks[0].w_frac - 0.5).abs() < 1e-9);
        assert!(!layout.ticks[0].failed);
        assert!((layout.ticks[1].x_frac - 0.5).abs() < 1e-9);
        assert!((layout.ticks[1].w_frac - 0.5).abs() < 1e-9);
        assert!(layout.ticks[1].failed);

        let mixed = vec![
            make_step(StepSort::Read, Some(100), Some(150), StepStatus::Completed),
            make_step(StepSort::Read, None, None, StepStatus::Completed),
        ];
        let ordinal = timeline_layout(&mixed);
        assert_eq!(ordinal.lanes, vec![(StepSort::Read, 2)]);
        assert!((ordinal.ticks[0].x_frac - 0.0).abs() < 1e-9);
        assert!((ordinal.ticks[1].x_frac - 0.5).abs() < 1e-9);
        assert!((ordinal.ticks[1].w_frac - 0.5).abs() < 1e-9);
        assert_eq!(
            timeline_accessible_label(&ordinal.lanes),
            "Timeline: 2 reads"
        );
    }

    #[test]
    fn table_filter_handles_query_failures_needs_and_cap() {
        let mut act = Activity::new();
        act.apply_root(
            &Envelope::new(Event::ItemStarted {
                kind: ItemKind::FileRead,
                title: "Read".to_owned(),
                input: Some(json!({"file_path": "src/lib.rs"})),
                parent: None,
            })
            .item("s1"),
            None,
        );
        act.apply_root(
            &Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Completed,
                output: None,
                error: None,
            })
            .item("s1"),
            None,
        );
        act.apply_root(
            &Envelope::new(Event::ItemStarted {
                kind: ItemKind::Command,
                title: "cargo test".to_owned(),
                input: Some(json!({"command": "cargo test"})),
                parent: None,
            })
            .item("s2"),
            None,
        );
        act.apply_root(
            &Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Failed,
                output: None,
                error: None,
            })
            .item("s2"),
            None,
        );
        act.apply_root(
            &Envelope::new(Event::QuestionRequested {
                questions: vec![],
                source: QuestionSource::Agent,
            })
            .request("q1"),
            None,
        );
        act.apply_root(
            &Envelope::new(Event::QuestionRequested {
                questions: vec![],
                source: QuestionSource::Agent,
            })
            .request("q2"),
            None,
        );
        act.apply_root(
            &Envelope::new(Event::QuestionResolved { answered: true }).request("q2"),
            None,
        );

        let (all, total) = table_rows(&act, "", false);
        assert_eq!(total, 4);
        assert_eq!(all.len(), 4);

        let (filtered, total) = table_rows(&act, "LIB.RS", false);
        assert_eq!(total, 1);
        assert_eq!(filtered[0].title, "Read src/lib.rs");

        // Resolved need q2 must be excluded when failures_only is true.
        let (fails, total) = table_rows(&act, "", true);
        assert_eq!(total, 2);
        assert_eq!(fails[0].status, "Failed");
        assert_eq!(fails[1].status, "Waiting");

        // Exercise the 500-row cap.
        let mut big = Activity::new();
        for i in 0..505 {
            big.apply_root(
                &Envelope::new(Event::ItemStarted {
                    kind: ItemKind::FileRead,
                    title: "Read".to_owned(),
                    input: Some(json!({"file_path": format!("f{i}.rs")})),
                    parent: None,
                })
                .item(format!("b{i}")),
                None,
            );
        }
        let (capped, total) = table_rows(&big, "", false);
        assert_eq!(total, 505);
        assert_eq!(capped.len(), TABLE_ROW_CAP);
    }

    #[test]
    fn mcp_grouping_names_top_eight_and_collapses_rest() {
        use agent_core::activity::McpToolUse;
        let tools: Vec<McpToolUse> = (1..=10)
            .rev()
            .map(|i| McpToolUse {
                tool: format!("t{i}"),
                calls: i,
                failed: usize::from(i == 1),
            })
            .collect();
        let servers = vec![McpServerUse {
            server: "srv".to_owned(),
            tools,
        }];
        let groups = group_mcp_usage(&servers, 8);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].heading, "srv · 55 calls · 1 failed");
        assert_eq!(groups[0].lines.len(), 9);
        assert_eq!(groups[0].lines[0], "t10 · 10 calls");
        assert_eq!(groups[0].lines[7], "t3 · 3 calls");
        assert_eq!(groups[0].lines[8], "other tools · 3 calls · 1 failed");
    }

    #[test]
    fn file_row_markup_escapes_names_and_bolds_changes() {
        assert_eq!(
            format_file_row_markup(
                "a&b.rs",
                FileUse {
                    read: 2,
                    changed: 1
                }
            ),
            "<b>a&amp;b.rs</b> · 2 reads, 1 change"
        );
        assert_eq!(
            format_file_row_markup(
                "c.rs",
                FileUse {
                    read: 1,
                    changed: 0
                }
            ),
            "c.rs · 1 read"
        );
    }
}
