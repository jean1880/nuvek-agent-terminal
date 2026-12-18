//! A folder's whole thread list. Outside a search an expanded folder group in the sidebar lists
//! only its newest threads (`FOLDER_ROWS_SHOWN`); its "Show all" row opens this dialog, which
//! lists every thread of the folder, newest first, under a filter box. Picking one opens it, as a
//! click on its sidebar row would, and closes the dialog.
//!
//! The list is what the sidebar was drawn from when the dialog opened (no store read): it does
//! not follow later changes, which a dialog the user is reading should not do anyway.

use super::*;
use crate::window::sidebar_model::{group_rows, show_all_label, title_matches};

impl AgentTerminalWindow {
    /// The row under an expanded folder group that leaves threads out: a button that opens
    /// [`Self::show_folder_threads`] for `folder`, saying how many threads it holds.
    pub(super) fn show_all_row(&self, folder: &str, total: usize, home: &str) -> gtk4::ListBoxRow {
        let obj = self.obj();
        let label = show_all_label(total);
        let button = Button::builder()
            .label(&label)
            .halign(Align::Start)
            .css_classes(["flat", "folder-show-all", "caption"])
            .build();
        let shown = crate::utils::tildify(folder, home);
        let name = format!("Show all {total} threads in {shown}");
        button.set_tooltip_text(Some(&name));
        button.update_property(&[gtk4::accessible::Property::Label(&name)]);
        let folder = folder.to_owned();
        button.connect_clicked(glib::clone!(
            #[weak]
            obj,
            move |_| {
                obj.imp().show_folder_threads(&folder);
            }
        ));
        gtk4::ListBoxRow::builder()
            .activatable(false)
            .selectable(false)
            .css_classes(["folder-show-all-row"])
            .child(&button)
            .build()
    }

    /// Every thread in `folder`'s sidebar group, newest first, in a dialog with a filter box.
    pub(super) fn show_folder_threads(&self, folder: &str) -> adw::Dialog {
        let obj = self.obj();
        let home = env::var("HOME").unwrap_or_default();
        let shown = crate::utils::tildify(folder, &home);
        let rows: Vec<SidebarRow> = group_rows(
            self.sidebar_rows(),
            &SearchQuery::parse(""),
            self.show_archived.get(),
        )
        .into_iter()
        .find(|(f, _)| f == folder)
        .map(|(_, rows)| rows)
        .unwrap_or_default();

        let dialog = adw::Dialog::builder()
            .title(format!("Threads in {shown}"))
            .content_width(480)
            .content_height(560)
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        let search = gtk4::SearchEntry::builder()
            .placeholder_text("Filter threads")
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        search.update_property(&[gtk4::accessible::Property::Label("Filter threads")]);
        toolbar.add_top_bar(&search);

        let list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(12)
            .valign(Align::Start)
            .build();
        list.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Threads in {shown}"
        ))]);
        let now = sidebar_now();
        let rows = Rc::new(rows);
        for row in rows.iter() {
            let line = Box::builder()
                .orientation(Orientation::Horizontal)
                .spacing(8)
                .margin_start(12)
                .margin_end(12)
                .margin_top(8)
                .margin_bottom(8)
                .build();
            let title = display_title(&row.title);
            line.append(
                &Label::builder()
                    .label(title)
                    .xalign(0.0)
                    .hexpand(true)
                    .ellipsize(gtk4::pango::EllipsizeMode::End)
                    .build(),
            );
            if row.archived {
                line.append(
                    &Label::builder()
                        .label("Archived")
                        .css_classes(["dim-label", "caption"])
                        .build(),
                );
            }
            let age = relative_time(now, row.updated_ms);
            line.append(
                &Label::builder()
                    .label(&age)
                    .css_classes(["dim-label", "caption", "numeric"])
                    .build(),
            );
            let item = gtk4::ListBoxRow::builder().child(&line).build();
            item.set_tooltip_text(Some(title));
            list.append(&item);
        }
        let filter = Rc::new(std::cell::RefCell::new(String::new()));
        list.set_filter_func(glib::clone!(
            #[strong]
            rows,
            #[strong]
            filter,
            move |item| {
                usize::try_from(item.index())
                    .ok()
                    .and_then(|at| rows.get(at))
                    .is_some_and(|row| title_matches(&row.title, &filter.borrow()))
            }
        ));
        search.connect_search_changed(glib::clone!(
            #[weak]
            list,
            #[strong]
            filter,
            move |entry| {
                *filter.borrow_mut() = entry.text().to_lowercase();
                list.invalidate_filter();
            }
        ));
        let open = Rc::new(glib::clone!(
            #[weak]
            obj,
            #[weak]
            dialog,
            #[strong]
            rows,
            move |at: usize| {
                let Some(row) = rows.get(at) else {
                    return;
                };
                dialog.close();
                obj.imp().open_row(&row.key);
            }
        ));
        list.connect_row_activated(glib::clone!(
            #[strong]
            open,
            move |_, item| {
                if let Ok(at) = usize::try_from(item.index()) {
                    open(at);
                }
            }
        ));
        // Enter in the filter opens the first thread it leaves.
        search.connect_activate(glib::clone!(
            #[strong]
            rows,
            #[strong]
            filter,
            move |_| {
                let text = filter.borrow().clone();
                if let Some(at) = rows.iter().position(|r| title_matches(&r.title, &text)) {
                    open(at);
                }
            }
        ));
        let empty = Label::builder()
            .label("No thread matches")
            .css_classes(["dim-label"])
            .margin_top(12)
            .margin_bottom(12)
            .build();
        list.set_placeholder(Some(&empty));

        let scrolled = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        toolbar.set_content(Some(&scrolled));
        dialog.set_child(Some(&toolbar));
        dialog.set_focus(Some(&search));
        dialog.present(Some(&*obj));
        dialog
    }
}
