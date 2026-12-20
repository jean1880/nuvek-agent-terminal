//! A page of every image in a thread and its sub-agents, newest first: the Changes panel's Images
//! page, and a dialog where there is no such panel. Each tile opens the viewer among them all,
//! says who the image came from, and has a link to where it sits in the conversation. It only
//! draws the list [`super::thread_images`] gives it.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use agent_core::attachment::{AttachmentRef, Origin};
use agent_kit::store::ImageRun;
use gtk4::{gio, glib};

use super::cards::label;
use super::image_dismissal;
use super::images;
use super::model::ThreadImage;

/// What a tile asks for.
pub enum Ask {
    /// The viewer on this image, over the given widget.
    Open(gtk4::Widget),
    /// The place in the conversation this image sits in.
    Context,
    /// Take this image off the page.
    Dismiss,
    /// Put it back (Undo of a dismissal).
    Restore,
}

pub type OnAsk = Rc<dyn Fn(Ask, &ThreadImage)>;

/// A tile's side on the page.
const TILE: i32 = 148;

pub struct ImageGallery {
    pub root: gtk4::Box,
    pages: gtk4::Stack,
    toasts: adw::ToastOverlay,
    store: gio::ListStore,
    count: gtk4::Label,
    restore: gtk4::Button,
    failed: adw::StatusPage,
    /// What the grid holds, in the thread's order (the grid itself is newest first).
    all: RefCell<Vec<ThreadImage>>,
    ask: OnAsk,
}

/// The item an image was opened from, in its own conversation.
#[derive(Debug, Clone, Copy)]
pub struct OpenedFrom<'a> {
    pub worker: Option<&'a str>,
    /// The worker's run, when known.
    pub run: Option<&'a ImageRun>,
    pub item: &'a str,
}

/// Where an image is in `all`: that item's copy in that run, else (the item was replaced, or its
/// run was not recorded) the item's copy in any run, else the same conversation's first copy.
pub fn index_of(all: &[ThreadImage], from: OpenedFrom<'_>, image: &str) -> Option<usize> {
    let same = |t: &ThreadImage| t.worker.as_deref() == from.worker && t.image.id == image;
    let in_item = |t: &ThreadImage| same(t) && t.item.as_deref() == Some(from.item);
    all.iter()
        .position(|t| in_item(t) && t.run.as_ref() == from.run)
        .or_else(|| all.iter().position(in_item))
        .or_else(|| all.iter().position(same))
}

/// "1 image", "12 images".
pub fn count_text(n: usize) -> String {
    if n == 1 {
        "1 image".to_owned()
    } else {
        format!("{n} images")
    }
}

/// The line under a tile: the sub-agent it came from, else who put it in the thread.
fn caption(t: &ThreadImage) -> String {
    match (&t.within, t.image.origin) {
        (Some(name), _) => name.clone(),
        (None, Origin::User) => "You".to_owned(),
        (None, _) => t.agent.clone().unwrap_or_else(|| "Agent".to_owned()),
    }
}

impl ImageGallery {
    /// `retry` reads the images again after a failure; `restore_all` puts every dismissed image
    /// back.
    pub fn new(
        ask: OnAsk,
        retry: impl Fn() + 'static,
        restore_all: impl Fn() + 'static,
    ) -> Rc<Self> {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .css_classes(["image-gallery"])
            .build();
        root.update_property(&[gtk4::accessible::Property::Label("Images")]);
        let count = label("", &["dim-label", "caption"]);
        count.set_hexpand(true);
        count.set_xalign(0.0);
        let restore = gtk4::Button::builder()
            .css_classes(["flat"])
            .valign(gtk4::Align::Center)
            .visible(false)
            .build();
        restore.connect_clicked(move |_| restore_all());
        let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        top.set_margin_start(12);
        top.set_margin_end(12);
        top.set_margin_top(6);
        top.append(&count);
        top.append(&restore);
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let grid = gtk4::GridView::builder()
            .model(&gtk4::NoSelection::new(Some(store.clone())))
            .min_columns(1)
            .max_columns(12)
            .margin_start(8)
            .margin_end(8)
            .margin_top(6)
            .margin_bottom(8)
            .build();
        grid.update_property(&[gtk4::accessible::Property::Label("Images in this thread")]);
        // The scroller holds the grid itself: only then does it draw just the tiles on show.
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&grid)
            .build();
        let shown = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        shown.append(&top);
        shown.append(&scroller);
        let status = |title: &str, text: &str| {
            let page = adw::StatusPage::builder()
                .title(title)
                .description(text)
                .vexpand(true)
                .build();
            page.add_css_class("compact");
            page
        };
        let empty = status(
            "No Images Yet",
            "Screenshots you attach, and images the agents and their sub-agents read or show, \
             gather here",
        );
        let failed = status("Couldn\u{2019}t Read the Images", "");
        let again = gtk4::Button::builder()
            .label("Try Again")
            .halign(gtk4::Align::Center)
            .build();
        again.connect_clicked(move |_| retry());
        failed.set_child(Some(&again));
        let loading = gtk4::Spinner::builder()
            .spinning(true)
            .halign(gtk4::Align::Center)
            .valign(gtk4::Align::Center)
            .build();
        loading.update_property(&[gtk4::accessible::Property::Label("Reading the images")]);
        let pages = gtk4::Stack::builder().vexpand(true).build();
        pages.add_named(&loading, Some("loading"));
        pages.add_named(&empty, Some("empty"));
        pages.add_named(&failed, Some("failed"));
        pages.add_named(&shown, Some("images"));
        let toasts = adw::ToastOverlay::new();
        toasts.set_vexpand(true);
        toasts.set_child(Some(&pages));
        root.append(&toasts);
        let this = Rc::new(Self {
            root,
            pages,
            toasts,
            store,
            count,
            restore,
            failed,
            all: RefCell::default(),
            ask,
        });
        let factory = gtk4::SignalListItemFactory::new();
        factory.connect_setup(|_, obj| {
            let Some(item) = obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            // The tile and its buttons take the focus and the keys; the item is only a place.
            item.set_activatable(false);
            let holder = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            holder.set_halign(gtk4::Align::Center);
            holder.set_margin_start(3);
            holder.set_margin_end(3);
            holder.set_margin_top(5);
            holder.set_margin_bottom(5);
            item.set_child(Some(&holder));
            if let Some(place) = holder.parent() {
                place.set_focusable(false);
            }
        });
        let weak = Rc::downgrade(&this);
        factory.connect_bind(move |_, obj| {
            let Some(item) = obj.downcast_ref::<gtk4::ListItem>() else {
                return;
            };
            let (Some(this), Some(holder)) = (weak.upgrade(), item.child()) else {
                return;
            };
            let Some(image) = item
                .item()
                .and_downcast::<glib::BoxedAnyObject>()
                .map(|o| o.borrow::<ThreadImage>().clone())
            else {
                return;
            };
            if let Some(holder) = holder.downcast_ref::<gtk4::Box>() {
                holder.append(&this.column(&image));
            }
        });
        factory.connect_unbind(|_, obj| {
            if let Some(holder) = obj
                .downcast_ref::<gtk4::ListItem>()
                .and_then(gtk4::ListItem::child)
                .and_downcast::<gtk4::Box>()
            {
                while let Some(child) = holder.first_child() {
                    holder.remove(&child);
                }
            }
        });
        grid.set_factory(Some(&factory));
        this
    }

    /// Draws `all` (in the thread's order) with `dismissed` more put away, newest first. Only
    /// what changed is edited, so the place the user scrolled to and their focus stay.
    pub fn refresh(self: &Rc<Self>, all: &[ThreadImage], dismissed: usize) {
        let newest_first =
            |list: &[ThreadImage]| -> Vec<ThreadImage> { list.iter().rev().cloned().collect() };
        let (old, new) = (newest_first(&self.all.borrow()), newest_first(all));
        for edit in image_dismissal::splices(&old, &new) {
            let added: Vec<glib::BoxedAnyObject> = edit
                .added
                .into_iter()
                .map(glib::BoxedAnyObject::new)
                .collect();
            self.store.splice(
                u32::try_from(edit.at).unwrap_or(u32::MAX),
                u32::try_from(edit.removed).unwrap_or(u32::MAX),
                &added,
            );
        }
        *self.all.borrow_mut() = all.to_vec();
        self.count.set_text(&count_text(all.len()));
        self.restore.set_visible(dismissed > 0);
        self.restore
            .set_label(&format!("Show Dismissed ({dismissed})"));
        // Everything put away is offered back, though nothing else is left to see.
        self.pages
            .set_visible_child_name(if all.is_empty() && dismissed == 0 {
                "empty"
            } else {
                "images"
            });
    }

    /// Says the images could not be read: in place of them, or above the ones already drawn.
    pub fn fail(&self, why: &str) {
        if self.all.borrow().is_empty() {
            self.failed
                .set_description(Some(&gtk4::glib::markup_escape_text(why)));
            self.pages.set_visible_child_name("failed");
        } else {
            self.count
                .set_text(&format!("The newest images are missing: {why}"));
        }
    }

    /// One image's tile, who it came from, and its buttons.
    fn column(self: &Rc<Self>, t: &ThreadImage) -> gtk4::Box {
        let refs: Rc<[AttachmentRef]> = vec![t.image.clone()].into();
        let weak: Weak<Self> = Rc::downgrade(self);
        let open: images::Open = {
            let (weak, t) = (weak.clone(), t.clone());
            Rc::new(move |from, _| {
                if let Some(this) = weak.upgrade() {
                    (this.ask)(Ask::Open(from.clone()), &t);
                }
            })
        };
        let tile = images::tile(
            &refs,
            0,
            (TILE, TILE),
            gtk4::ContentFit::Cover,
            &Rc::new(t.agent.clone()),
            Some(&open),
        );
        tile.add_css_class("gallery-tile");
        tile.set_halign(gtk4::Align::Center);
        let from = images::source_text(&t.image, t.agent.as_deref(), t.within.as_deref());
        tile.update_property(&[gtk4::accessible::Property::Label(&format!(
            "{}, {from}",
            t.image.accessible_label()
        ))]);
        let who = label(&caption(t), &["dim-label", "caption"]);
        who.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        who.set_max_width_chars(1);
        who.set_hexpand(true);
        who.set_xalign(0.5);
        who.set_tooltip_text(Some(&from));
        let dismiss = gtk4::Button::from_icon_name("at-window-close-symbolic");
        dismiss.add_css_class("flat");
        dismiss.add_css_class("circular");
        dismiss.add_css_class("gallery-dismiss");
        dismiss.set_valign(gtk4::Align::Center);
        dismiss.set_tooltip_text(Some("Dismiss Image"));
        dismiss.update_property(&[gtk4::accessible::Property::Label("Dismiss Image")]);
        {
            let (weak, t) = (weak.clone(), t.clone());
            dismiss.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    (this.ask)(Ask::Dismiss, &t);
                    this.offer_undo(&t);
                }
            });
        }
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        line.append(&who);
        line.append(&dismiss);
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        column.set_size_request(TILE, -1);
        column.append(&tile);
        column.append(&line);
        if t.item.is_some() {
            let link = gtk4::Button::with_label("Show in Conversation");
            link.add_css_class("flat");
            link.add_css_class("gallery-context");
            link.set_halign(gtk4::Align::Center);
            link.set_tooltip_text(Some(match t.worker {
                Some(_) => "Open this sub-agent\u{2019}s steps at the one with this image",
                None => "Go to the message or step this image is in",
            }));
            let t = t.clone();
            link.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    (this.ask)(Ask::Context, &t);
                }
            });
            column.append(&link);
        }
        column
    }

    /// Says an image was dismissed, with a way back.
    fn offer_undo(self: &Rc<Self>, t: &ThreadImage) {
        let toast = adw::Toast::new("Image dismissed");
        toast.set_button_label(Some("Undo"));
        let (weak, t) = (Rc::downgrade(self), t.clone());
        toast.connect_button_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                (this.ask)(Ask::Restore, &t);
            }
        });
        self.toasts.add_toast(toast);
    }

    /// The page on show: loading, empty, failed or images (tests).
    #[cfg(test)]
    pub fn page(&self) -> String {
        self.pages
            .visible_child_name()
            .map(String::from)
            .unwrap_or_default()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use agent_core::attachment::AttachmentKind;

    pub(crate) fn shot(worker: Option<&str>, item: &str, id: char) -> ThreadImage {
        ThreadImage {
            worker: worker.map(str::to_owned),
            run: None,
            item: Some(item.to_owned()),
            place: None,
            image: AttachmentRef {
                id: id.to_string().repeat(64),
                kind: AttachmentKind::Image,
                mime: "image/png".into(),
                width: 10,
                height: 10,
                bytes: 10,
                name: None,
                origin: Origin::User,
            },
            agent: None,
            within: worker.map(str::to_owned),
        }
    }

    #[test]
    fn an_image_is_found_in_its_own_item_and_conversation() {
        let all = [
            shot(None, "a", 'e'),
            shot(Some("w"), "a", 'e'),
            shot(None, "b", 'f'),
            shot(None, "c", 'e'),
        ];
        let e = "e".repeat(64);
        let at = |worker, item, image: &str| {
            index_of(
                &all,
                OpenedFrom {
                    worker,
                    run: None,
                    item,
                },
                image,
            )
        };
        assert_eq!(at(None, "c", &e), Some(3));
        assert_eq!(at(None, "a", &e), Some(0));
        // A worker's ids are its own: the same id there is another item.
        assert_eq!(at(Some("w"), "a", &e), Some(1));
        // The item is gone: the conversation's first copy.
        assert_eq!(at(None, "gone", &e), Some(0));
        assert_eq!(at(Some("w"), "b", &"f".repeat(64)), None);
        // The same id and image in two runs: the run it was opened from.
        let run = |generation| ImageRun {
            generation,
            run: None,
        };
        let runs = [1, 2].map(|generation| ThreadImage {
            run: Some(run(generation)),
            ..shot(Some("w"), "a", 'e')
        });
        for (index, generation) in [(0, 1), (1, 2)] {
            let from = OpenedFrom {
                worker: Some("w"),
                run: Some(&run(generation)),
                item: "a",
            };
            assert_eq!(index_of(&runs, from, &e), Some(index));
        }
        assert_eq!(count_text(1), "1 image");
        assert_eq!(count_text(0), "0 images");
        assert_eq!(caption(&all[0]), "You");
        assert_eq!(caption(&all[1]), "w");
    }

    /// New images go in front of the drawn ones, and dismissed ones out of them, without
    /// rebuilding the rest; only the tiles on show are drawn; a failed read is said. Called on the
    /// display tests' private display.
    pub(crate) fn gallery_ui_checks() {
        let ctx = glib::MainContext::ref_thread_default();
        let asked: Rc<RefCell<Vec<(&'static str, String)>>> = Rc::default();
        let log = asked.clone();
        let restored = Rc::new(std::cell::Cell::new(0));
        let all_back = restored.clone();
        let gallery = ImageGallery::new(
            Rc::new(move |ask, t| {
                let what = match ask {
                    Ask::Open(_) => "open",
                    Ask::Context => "context",
                    Ask::Dismiss => "dismiss",
                    Ask::Restore => "restore",
                };
                log.borrow_mut()
                    .push((what, t.item.clone().unwrap_or_default()))
            }),
            || {},
            move || all_back.set(all_back.get() + 1),
        );
        assert_eq!(gallery.page(), "loading");
        gallery.fail("a reason & more");
        assert_eq!(gallery.page(), "failed");
        gallery.refresh(&[], 0);
        assert_eq!(gallery.page(), "empty");
        // Everything dismissed: nothing to see, but the way back.
        gallery.refresh(&[], 2);
        assert_eq!(gallery.page(), "images");
        assert_eq!(
            gallery.restore.label().as_deref(),
            Some("Show Dismissed (2)")
        );
        gallery.restore.emit_clicked();
        assert_eq!(restored.get(), 1);
        let window = gtk4::Window::builder()
            .default_width(700)
            .default_height(500)
            .child(&gallery.root)
            .build();
        window.present();
        let mut all: Vec<ThreadImage> = (0..3000)
            .map(|i| shot(None, &format!("i{i}"), 'a'))
            .collect();
        gallery.refresh(&all, 0);
        assert_eq!(gallery.page(), "images");
        assert_eq!(gallery.store.n_items(), 3000);
        assert!(!gallery.restore.is_visible());
        assert_eq!(gallery.count.text(), "3000 images");
        let tiles = |g: &ImageGallery| {
            crate::testutil::descendants(g.root.upcast_ref())
                .into_iter()
                .filter(|w| w.has_css_class("gallery-tile"))
                .count()
        };
        assert!(
            crate::testutil::pump_until(&ctx, 5, || window.width() > 0 && tiles(&gallery) > 0),
            "tiles are drawn"
        );
        crate::testutil::settle(&ctx);
        // The grid draws the tiles on show and a few around them, not all.
        assert!(
            tiles(&gallery) < 1000,
            "only the tiles on show are drawn: {} of 3000",
            tiles(&gallery)
        );
        let grid = crate::testutil::find_first::<gtk4::GridView>(gallery.root.upcast_ref())
            .expect("the grid");
        assert!(grid
            .parent()
            .is_some_and(|p| p.is::<gtk4::ScrolledWindow>()));
        assert!(crate::testutil::has_accessible_label(
            grid.upcast_ref(),
            "Images in this thread"
        ));
        // The newest is first, and a later one is put in front without rebuilding the rest.
        let item_at = |g: &ImageGallery, i: u32| {
            g.store
                .item(i)
                .and_downcast::<glib::BoxedAnyObject>()
                .expect("an item")
        };
        let newest = item_at(&gallery, 0);
        assert_eq!(
            item_at(&gallery, 0).borrow::<ThreadImage>().item.as_deref(),
            Some("i2999")
        );
        all.push(shot(Some("kid"), "new", 'b'));
        gallery.refresh(&all, 0);
        assert_eq!(gallery.store.n_items(), 3001);
        assert_eq!(item_at(&gallery, 1), newest, "kept, not rebuilt");
        // A failure keeps what is drawn and says so.
        gallery.fail("busy");
        assert_eq!(gallery.page(), "images");
        assert!(gallery.count.text().contains("busy"));
        // The first tile's links.
        let first = crate::testutil::find_by_class::<gtk4::Button>(
            gallery.root.upcast_ref(),
            "gallery-context",
        )
        .expect("a link to the conversation");
        let column = first.parent().expect("its tile column");
        let dismiss = crate::testutil::find_all_by_class::<gtk4::Button>(
            column.upcast_ref(),
            "gallery-dismiss",
        )
        .pop()
        .expect("a dismiss button");
        assert!(crate::testutil::has_accessible_label(
            dismiss.upcast_ref(),
            "Dismiss Image"
        ));
        assert_eq!(dismiss.tooltip_text().as_deref(), Some("Dismiss Image"));
        first.emit_clicked();
        assert_eq!(*asked.borrow(), [("context", "new".to_owned())]);
        asked.borrow_mut().clear();
        // Dismissing asks, and offers Undo; the page then lists one fewer.
        dismiss.emit_clicked();
        assert_eq!(*asked.borrow(), [("dismiss", "new".to_owned())]);
        let gone = all.pop().expect("newest");
        gallery.refresh(&all, 1);
        assert_eq!(gallery.store.n_items(), 3000);
        assert_eq!(item_at(&gallery, 0), newest, "the rest is kept");
        assert_eq!(gallery.count.text(), "3000 images");
        assert!(gallery.restore.is_visible());
        assert_eq!(
            gallery.restore.label().as_deref(),
            Some("Show Dismissed (1)")
        );
        // Restored, it goes back where it was.
        all.push(gone);
        gallery.refresh(&all, 0);
        assert_eq!(gallery.store.n_items(), 3001);
        assert_eq!(item_at(&gallery, 1), newest);
        assert!(!gallery.restore.is_visible());
        window.destroy();
    }
}
