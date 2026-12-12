//! A page of every image in a thread and its sub-agents, newest first: the Changes panel's Images
//! page, and a dialog where there is no such panel. Each tile opens the viewer among them all,
//! says who the image came from, and has a link to where it sits in the conversation. It only
//! draws the list [`super::thread_images`] gives it.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use agent_core::attachment::{AttachmentRef, Origin};
use agent_kit::store::ImageRun;

use super::cards::label;
use super::images;
use super::model::ThreadImage;

/// What a tile asks for.
pub enum Ask {
    /// The viewer on this image, over the given widget.
    Open(gtk4::Widget),
    /// The place in the conversation this image sits in.
    Context,
}

pub type OnAsk = Rc<dyn Fn(Ask, &ThreadImage)>;

/// A tile's side on the page.
const TILE: i32 = 148;
/// The newest images drawn at first, and how many more each press of the button draws.
const PAGE: usize = 60;

pub struct ImageGallery {
    pub root: gtk4::Box,
    pages: gtk4::Stack,
    flow: gtk4::FlowBox,
    count: gtk4::Label,
    older: gtk4::Button,
    failed: adw::StatusPage,
    /// The whole list, in the thread's order, and how many of its oldest are not drawn.
    all: RefCell<Vec<ThreadImage>>,
    undrawn: Cell<usize>,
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
    /// `retry` reads the images again after a failure.
    pub fn new(ask: OnAsk, retry: impl Fn() + 'static) -> Rc<Self> {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .css_classes(["image-gallery"])
            .build();
        root.update_property(&[gtk4::accessible::Property::Label("Images")]);
        let count = label("", &["dim-label", "caption"]);
        count.set_margin_start(12);
        count.set_margin_end(12);
        count.set_margin_top(6);
        let flow = gtk4::FlowBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .homogeneous(true)
            .min_children_per_line(1)
            .max_children_per_line(12)
            .column_spacing(6)
            .row_spacing(10)
            .valign(gtk4::Align::Start)
            .margin_start(8)
            .margin_end(8)
            .margin_top(6)
            .margin_bottom(8)
            .build();
        flow.update_property(&[gtk4::accessible::Property::Label("Images in this thread")]);
        let older = gtk4::Button::builder()
            .css_classes(["flat"])
            .halign(gtk4::Align::Center)
            .margin_bottom(8)
            .visible(false)
            .build();
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        list.append(&flow);
        list.append(&older);
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        let shown = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        shown.append(&count);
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
        root.append(&pages);
        let this = Rc::new(Self {
            root,
            pages,
            flow,
            count,
            older,
            failed,
            all: RefCell::default(),
            undrawn: Cell::new(0),
            ask,
        });
        let weak = Rc::downgrade(&this);
        this.older.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.draw_older();
            }
        });
        this
    }

    /// Draws `all` (in the thread's order). Images that only came after the ones drawn are added
    /// in front of them, so the place the user scrolled to and their focus stay.
    pub fn refresh(self: &Rc<Self>, all: &[ThreadImage]) {
        let drawn = self.all.borrow().len();
        let grew = drawn > 0 && all.len() >= drawn && all[..drawn] == self.all.borrow()[..];
        if !grew {
            while let Some(child) = self.flow.first_child() {
                self.flow.remove(&child);
            }
            self.undrawn.set(all.len().saturating_sub(PAGE));
        }
        let from = if grew { drawn } else { self.undrawn.get() };
        *self.all.borrow_mut() = all.to_vec();
        for t in &all[from..] {
            self.flow.insert(&self.slot(t), 0);
        }
        self.count.set_text(&count_text(all.len()));
        self.label_older();
        self.pages
            .set_visible_child_name(if all.is_empty() { "empty" } else { "images" });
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

    fn draw_older(self: &Rc<Self>) {
        let to = self.undrawn.get();
        let from = to.saturating_sub(PAGE);
        let older: Vec<ThreadImage> = self.all.borrow()[from..to].to_vec();
        let mut first = None;
        for t in older.iter().rev() {
            let slot = self.slot(t);
            self.flow.insert(&slot, -1);
            first.get_or_insert(slot);
        }
        self.undrawn.set(from);
        self.label_older();
        // The button may have gone with its last page: the focus goes on to what it drew.
        if let Some(slot) = first {
            slot.child_focus(gtk4::DirectionType::TabForward);
        }
    }

    fn label_older(&self) {
        let left = self.undrawn.get();
        self.older.set_visible(left > 0);
        self.older
            .set_label(&format!("Show Older ({})", count_text(left)));
    }

    fn slot(self: &Rc<Self>, t: &ThreadImage) -> gtk4::FlowBoxChild {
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
            images::Detail::Thumbnail,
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
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        column.append(&tile);
        column.append(&who);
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
        let slot = gtk4::FlowBoxChild::new();
        // The tile and its link take the focus and the keys; the slot is only a place.
        slot.set_focusable(false);
        slot.set_child(Some(&column));
        slot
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

    /// New images go in front of the drawn ones without rebuilding them, a long list is drawn a
    /// page at a time, and a failed read is said. Called on the display tests' private display.
    pub(crate) fn gallery_ui_checks() {
        let asked: Rc<RefCell<Vec<(bool, String)>>> = Rc::default();
        let log = asked.clone();
        let gallery = ImageGallery::new(
            Rc::new(move |ask, t| {
                log.borrow_mut().push((
                    matches!(ask, Ask::Context),
                    t.item.clone().unwrap_or_default(),
                ))
            }),
            || {},
        );
        assert_eq!(gallery.page(), "loading");
        gallery.fail("a reason & more");
        assert_eq!(gallery.page(), "failed");
        gallery.refresh(&[]);
        assert_eq!(gallery.page(), "empty");
        let slots = |g: &ImageGallery| {
            let mut n = 0;
            while g.flow.child_at_index(n).is_some() {
                n += 1;
            }
            n as usize
        };
        let mut all: Vec<ThreadImage> = (0..PAGE + 5)
            .map(|i| shot(None, &format!("i{i}"), 'a'))
            .collect();
        gallery.refresh(&all);
        assert_eq!((gallery.page().as_str(), slots(&gallery)), ("images", PAGE));
        assert!(gallery.older.is_visible());
        let newest = gallery.flow.child_at_index(0).expect("newest");
        all.push(shot(Some("kid"), "new", 'b'));
        gallery.refresh(&all);
        assert_eq!(slots(&gallery), PAGE + 1);
        assert_eq!(
            gallery.flow.child_at_index(1),
            Some(newest),
            "kept, not rebuilt"
        );
        gallery.older.emit_clicked();
        assert_eq!(slots(&gallery), all.len());
        assert!(!gallery.older.is_visible());
        // A failure keeps what is drawn and says so.
        gallery.fail("busy");
        assert_eq!(gallery.page(), "images");
        assert!(gallery.count.text().contains("busy"));
        let first = gallery.flow.child_at_index(0).expect("slot");
        let link = crate::testutil::descendants(first.upcast_ref())
            .into_iter()
            .find(|w| w.has_css_class("gallery-context"))
            .and_downcast::<gtk4::Button>()
            .expect("a link to the conversation");
        link.emit_clicked();
        assert_eq!(*asked.borrow(), [(true, "new".to_owned())]);
    }
}
