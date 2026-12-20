//! Every image of a thread and of the workers it delegated to, as one list: what the Images page
//! and dialog draw ([`super::image_gallery`]), what the viewer steps through, and the way from an
//! image to where it sits in the conversation.
//!
//! The list comes from the store through the window's [`ImageSource`], since the view replays
//! only the newest part of a long history (and less of a worker's). It is read when a gallery is
//! shown or an image opened, and again only once an event brought a new image. A view with no
//! source (a demo, a test) lists what its own transcript holds. An image in a part of the history
//! the view does not hold has the stored conversation around it opened in a dialog, read only.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use agent_core::adapter::Driver;
use agent_core::attachment::{refs_in, AttachmentRef};
use agent_core::event::{Envelope, Event};
use agent_kit::store::{StoredEvent, StoredImage};
use gtk4::glib;
use gtk4::prelude::*;

use super::activity_map::MapEvent;
use super::cards::RowEvent;
use super::image_dismissal;
use super::image_gallery::{index_of, Ask, ImageGallery, OpenedFrom};
use super::images::{self, Viewed};
use super::model::{ThreadImage, Transcript};
use super::subagents::SubagentPanel;
use super::{ChatView, Inner, ViewAction};
use crate::chat::ImageSource;

/// How long new images gather before the shown gallery reads again.
const GATHER: Duration = Duration::from_millis(300);
/// How long opening an image waits for the whole list before showing what the view holds.
const OPEN_WAIT: Duration = Duration::from_millis(600);

/// The stored part's own id in its panel.
const CONTEXT_ID: &str = "stored-context";

#[derive(Default)]
pub(super) struct ThreadImages {
    source: RefCell<Option<Rc<dyn ImageSource>>>,
    /// The last list read, and how many image events had come when its read began.
    list: RefCell<Option<(u64, Rc<[ThreadImage]>)>>,
    /// The images taken off the page, oldest dismissal first, as [`image_dismissal::key`] makes
    /// them; read with the first list, then kept here and saved on each change.
    dismissed: RefCell<Vec<String>>,
    dismissed_read: Cell<bool>,
    /// Image events so far.
    events: Cell<u64>,
    queued: Cell<bool>,
    /// The Images page, kept for the panel it is put in.
    page: RefCell<Option<Rc<ImageGallery>>>,
    /// Every gallery there is: the page and an open dialog's.
    galleries: RefCell<Vec<Weak<ImageGallery>>>,
    dialog: glib::WeakRef<adw::Dialog>,
    /// Times the way to an image was asked for: a slow answer to an earlier one is dropped.
    asked: Cell<u64>,
    /// The stored conversation around an image, while its dialog is open.
    context: RefCell<Option<Rc<StoredContext>>>,
}

/// A part of the stored history on its own: its own reducer, never the thread's.
struct StoredContext {
    panel: Rc<SubagentPanel>,
    model: RefCell<Transcript>,
    of: ThreadImage,
}

impl StoredContext {
    fn refresh(&self, changed: &[String]) {
        let what = match &self.of.within {
            Some(name) => format!("{name} \u{b7} an earlier part of the history"),
            None => "An earlier part of this conversation".to_owned(),
        };
        self.panel.refresh_excerpt(
            &self.model.borrow(),
            "Around This Image",
            &what,
            &changed.iter().cloned().collect(),
        );
    }
}

impl ThreadImages {
    /// The last list read, unless an image came since.
    fn fresh(&self) -> Option<Rc<[ThreadImage]>> {
        let list = self.list.borrow();
        let (events, images) = list.as_ref()?;
        (*events == self.events.get()).then(|| images.clone())
    }

    /// `list` without the dismissed images.
    fn shown(&self, list: &[ThreadImage]) -> Rc<[ThreadImage]> {
        image_dismissal::visible(list, &self.dismissed.borrow()).into()
    }

    fn live(&self) -> Vec<Rc<ImageGallery>> {
        let mut galleries = self.galleries.borrow_mut();
        galleries.retain(|g| g.strong_count() > 0);
        galleries.iter().filter_map(Weak::upgrade).collect()
    }
}

/// Whether `env` puts an image in a conversation.
fn brings_image(env: &Envelope) -> bool {
    match &env.event {
        Event::Attachments { refs } => !refs.is_empty(),
        Event::ItemStarted { input, .. } => !refs_in(input.as_ref()).is_empty(),
        _ => false,
    }
}

/// A stored image as the view lists it. The transcript names the provider's own sub-agent an
/// image of this thread came from, for the part of the history it holds.
fn listed(stored: StoredImage, model: &Transcript) -> ThreadImage {
    let within = match (&stored.worker, &stored.item) {
        (Some(worker), _) => Some(worker.name.clone()),
        (None, Some(item)) => model.subagent_around(item),
        (None, None) => None,
    };
    let run = stored.worker.as_ref().and_then(|w| w.run.clone());
    ThreadImage {
        run,
        place: Some(stored.place),
        agent: stored
            .driver
            .as_deref()
            .and_then(Driver::from_key)
            .map(|d| d.info().label.to_owned()),
        worker: stored.worker.map(|w| w.id),
        item: stored.item,
        image: stored.image,
        within,
    }
}

fn place_of(t: &ThreadImage) -> OpenedFrom<'_> {
    OpenedFrom {
        worker: t.worker.as_deref(),
        run: t.run.as_ref(),
        item: t.item.as_deref().unwrap_or_default(),
    }
}

impl ChatView {
    /// Where the view reads every image of its thread and the thread's workers.
    pub fn set_image_source(&self, source: Rc<dyn ImageSource>) {
        if let Some(inner) = self.inner() {
            *inner.images.source.borrow_mut() = Some(source);
        }
    }

    /// The thread's images for the Changes panel's Images page: built once.
    pub fn image_gallery(&self) -> Option<gtk4::Widget> {
        let inner = self.inner()?;
        let built = inner.images.page.borrow().clone();
        let gallery = built.unwrap_or_else(|| {
            let gallery = inner.new_gallery();
            *inner.images.page.borrow_mut() = Some(gallery.clone());
            gallery
        });
        Some(gallery.root.clone().upcast())
    }

    /// The same images in a dialog, for a thread with no Changes panel.
    pub fn show_images_dialog(&self) {
        let Some(inner) = self.inner() else { return };
        let gallery = inner.new_gallery();
        let dialog = super::panels::follow_dialog("Images", 760, 640, &gallery.root);
        inner.images.dialog.set(Some(&dialog));
        // The dialog holds its gallery until it closes.
        let held = RefCell::new(Some(gallery));
        adw::prelude::AdwDialogExt::connect_closed(&dialog, move |_| {
            held.borrow_mut().take();
        });
        inner.present_dialog(&dialog);
    }
}

impl Inner {
    /// The images dialog, while it is open.
    pub(super) fn images_dialog(&self) -> Option<adw::Dialog> {
        self.images.dialog.upgrade()
    }

    fn new_gallery(self: &Rc<Self>) -> Rc<ImageGallery> {
        let weak = Rc::downgrade(self);
        let again = weak.clone();
        let all = weak.clone();
        let gallery = ImageGallery::new(
            Rc::new(move |ask, t| {
                let Some(inner) = weak.upgrade() else { return };
                match ask {
                    Ask::Open(from) => inner.open_image(&from, place_of(t), &t.image),
                    Ask::Context => inner.show_image_context(t),
                    Ask::Dismiss => inner.set_dismissed(t, true),
                    Ask::Restore => inner.set_dismissed(t, false),
                }
            }),
            move || {
                if let Some(inner) = again.upgrade() {
                    inner.refresh_galleries();
                }
            },
            move || {
                if let Some(inner) = all.upgrade() {
                    inner.restore_dismissed();
                }
            },
        );
        self.images
            .galleries
            .borrow_mut()
            .push(Rc::downgrade(&gallery));
        let weak = Rc::downgrade(self);
        // Whatever came while it was hidden is caught up with when it is shown.
        gallery.root.connect_map(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_galleries();
            }
        });
        gallery
    }

    /// Notes an event of this thread or of one of its workers: an image in it makes the list
    /// stale, and a gallery on show reads again shortly.
    pub(super) fn note_image(self: &Rc<Self>, env: &Envelope) {
        if !brings_image(env) {
            return;
        }
        self.images.events.set(self.images.events.get() + 1);
        if !self.images.live().iter().any(|g| g.root.is_mapped())
            || self.images.queued.replace(true)
        {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(GATHER, move || {
            if let Some(inner) = weak.upgrade() {
                inner.images.queued.set(false);
                inner.refresh_galleries();
            }
        });
    }

    fn refresh_galleries(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(inner) = weak.upgrade() else { return };
            let read = inner.read_images().await;
            match &read {
                Ok(list) => inner.draw(list),
                Err(why) => inner.images.live().iter().for_each(|g| g.fail(why)),
            }
        });
    }

    /// Draws `list` (every image, dismissed ones included) in every gallery there is.
    fn draw(&self, list: &[ThreadImage]) {
        let dismissed = self.images.dismissed.borrow();
        let shown = image_dismissal::visible(list, &dismissed);
        let away = image_dismissal::present(list, &dismissed);
        drop(dismissed);
        for gallery in self.images.live() {
            gallery.refresh(&shown, away);
        }
    }

    /// The list last known, for a change that needs no new read.
    fn known_images(self: &Rc<Self>) -> Vec<ThreadImage> {
        match self.images.list.borrow().as_ref() {
            Some((_, list)) => list.to_vec(),
            None => self.model.borrow().images(),
        }
    }

    /// Takes `t` off the Images page, or puts it back, and saves the set.
    fn set_dismissed(self: &Rc<Self>, t: &ThreadImage, away: bool) {
        let key = image_dismissal::key(t);
        {
            let mut kept = self.images.dismissed.borrow_mut();
            kept.retain(|k| *k != key);
            if away {
                kept.push(key);
            }
        }
        self.save_dismissed();
    }

    /// Puts every dismissed image back.
    fn restore_dismissed(self: &Rc<Self>) {
        self.images.dismissed.borrow_mut().clear();
        self.save_dismissed();
    }

    fn save_dismissed(self: &Rc<Self>) {
        // What is held now is newer than anything a read still under way brings back.
        self.images.dismissed_read.set(true);
        let keys = self.images.dismissed.borrow().clone();
        if let Some(source) = self.images.source.borrow().clone() {
            source.set_dismissed(keys);
        }
        let list = self.known_images();
        self.draw(&list);
    }

    /// The whole list: the last one read while nothing came since, else read now.
    async fn read_images(self: &Rc<Self>) -> Result<Rc<[ThreadImage]>, String> {
        let source = self.images.source.borrow().clone();
        let Some(source) = source else {
            return Ok(self.model.borrow().images().into());
        };
        if let Some(list) = self.images.fresh() {
            return Ok(list);
        }
        let began = self.images.events.get();
        let stored = source.read().await?;
        if !self.images.dismissed_read.get() {
            let kept = source.dismissed().await?;
            // A change made while it was read (`save_dismissed` sets the flag) is newer than
            // what was stored.
            if !self.images.dismissed_read.replace(true) {
                *self.images.dismissed.borrow_mut() = kept;
            }
        }
        let list: Rc<[ThreadImage]> = {
            let model = self.model.borrow();
            stored.into_iter().map(|s| listed(s, &model)).collect()
        };
        // Reads overlap: one that began earlier never replaces a later one's list.
        let mut kept = self.images.list.borrow_mut();
        match kept.as_ref() {
            Some((events, newer)) if *events > began => Ok(newer.clone()),
            _ => {
                *kept = Some((began, list.clone()));
                Ok(list)
            }
        }
    }

    /// The viewer on image `image` of the item at `place` (of a worker's conversation, or this one),
    /// with every image of the thread and its sub-agents a Left or Right away. While the list
    /// cannot be read in time, what the transcript holds; an image in neither is shown alone.
    pub(super) fn open_image(
        self: &Rc<Self>,
        from: &gtk4::Widget,
        place: OpenedFrom<'_>,
        image: &AttachmentRef,
    ) {
        let at = |list: &[ThreadImage]| index_of(list, place, &image.id);
        if let Some(list) = self.images.fresh().map(|l| self.images.shown(&l)) {
            if let Some(index) = at(&list) {
                self.present_viewer(from, list, index);
                return;
            }
        }
        let weak = Rc::downgrade(self);
        let (from, image) = (from.downgrade(), image.clone());
        let worker = place.worker.map(str::to_owned);
        let (run, item) = (place.run.cloned(), place.item.to_owned());
        glib::spawn_future_local(async move {
            let Some(inner) = weak.upgrade() else { return };
            let read = glib::future_with_timeout(OPEN_WAIT, inner.read_images()).await;
            let Some(from) = from.upgrade() else { return };
            let place = OpenedFrom {
                worker: worker.as_deref(),
                run: run.as_ref(),
                item: &item,
            };
            let at = |list: &[ThreadImage]| index_of(list, place, &image.id);
            let held = inner.model.borrow().images();
            let found = [read.ok().and_then(Result::ok), Some(held.into())]
                .into_iter()
                .flatten()
                .map(|list| inner.images.shown(&list))
                .find_map(|list| at(&list).map(|index| (list, index)));
            match found {
                Some((list, index)) => inner.present_viewer(&from, list, index),
                None => images::open_viewer(
                    &from,
                    images::viewed(std::slice::from_ref(&image), None),
                    0,
                    None,
                ),
            }
        });
    }

    fn present_viewer(self: &Rc<Self>, from: &gtk4::Widget, list: Rc<[ThreadImage]>, index: usize) {
        let viewed: Rc<[Viewed]> = list
            .iter()
            .map(|t| Viewed {
                image: t.image.clone(),
                agent: t.agent.clone(),
                within: t.within.clone(),
                placed: t.item.is_some(),
            })
            .collect();
        let weak = Rc::downgrade(self);
        let jump: images::Jump = Rc::new(move |i| {
            if let (Some(inner), Some(t)) = (weak.upgrade(), list.get(i)) {
                inner.show_image_context(t);
            }
        });
        images::open_viewer(from, viewed, index, Some(jump));
    }

    /// Goes to where `t` sits: its message or step in this conversation, or its worker's
    /// inspector at the step. When the history loaded here does not reach it, the stored
    /// conversation around it opens instead.
    pub(super) fn show_image_context(self: &Rc<Self>, t: &ThreadImage) {
        let Some(item) = t.item.as_deref() else {
            return;
        };
        self.images.asked.set(self.images.asked.get() + 1);
        if let Some(worker) = t.worker.as_deref() {
            let shown = t
                .run
                .as_ref()
                .is_some_and(|run| self.show_worker_image(worker, run, item, &t.image.id));
            if !shown {
                self.show_stored_context(t);
            }
            return;
        }
        if self.model.borrow().get(item).is_none() {
            self.show_stored_context(t);
            return;
        }
        // Whatever covers the conversation gives way to it.
        let covers = [
            self.images_dialog(),
            self.worker_dialog(),
            self.subagent_panel
                .borrow()
                .as_ref()
                .map(|p| p.dialog().clone()),
        ];
        for dialog in covers.into_iter().flatten() {
            adw::prelude::AdwDialogExt::close(&dialog);
        }
        self.map_event(MapEvent::ShowItem(item.to_owned()));
        self.emit(ViewAction::ConversationShown);
    }

    /// Reads the stored conversation around `t` and shows it in a dialog, at `t`'s step.
    fn show_stored_context(self: &Rc<Self>, t: &ThreadImage) {
        let source = self.images.source.borrow().clone();
        let (Some(source), Some(place)) = (source, t.place.clone()) else {
            self.worker_notice("The conversation around this image is not available.");
            return;
        };
        let (weak, t) = (Rc::downgrade(self), t.clone());
        let asked = self.images.asked.get();
        glib::spawn_future_local(async move {
            let read = source.around(&place, t.run.as_ref()).await;
            let Some(inner) = weak.upgrade() else { return };
            // The user has gone to another image since.
            if inner.images.asked.get() != asked {
                return;
            }
            match read {
                Ok(events) => inner.present_stored_context(t, events),
                Err(why) => inner.worker_notice(&format!(
                    "The conversation around this image could not be read: {why}."
                )),
            }
        });
    }

    fn present_stored_context(self: &Rc<Self>, t: ThreadImage, events: Vec<StoredEvent>) {
        let Some(item) = t.item.clone() else { return };
        let mut model = Transcript::new();
        // An event that names no agent is the one's before it.
        let mut driver = events
            .iter()
            .find_map(|e| e.driver.as_deref().and_then(Driver::from_key))
            .unwrap_or_else(|| self.backend.status().driver);
        for event in events {
            driver = event
                .driver
                .as_deref()
                .and_then(Driver::from_key)
                .unwrap_or(driver);
            let mut envelope = event.envelope;
            envelope.raw = None;
            model.apply(&envelope, driver);
        }
        if model.get(&item).is_none() {
            self.worker_notice("The conversation around this image is not available.");
            return;
        }
        // History: nothing in it runs or can be answered.
        model.settle_stale();
        model.mark_replayed();
        let mut owners = model.open_around(&item);
        let context = Rc::new_cyclic(|this: &Weak<StoredContext>| {
            let (weak, this) = (Rc::downgrade(self), this.clone());
            let panel = SubagentPanel::new(
                CONTEXT_ID,
                Rc::new(move |event| {
                    if let (Some(inner), Some(context)) = (weak.upgrade(), this.upgrade()) {
                        inner.stored_context_row(&context, event);
                    }
                }),
            );
            StoredContext {
                panel,
                model: RefCell::new(model),
                of: t,
            }
        });
        let weak = Rc::downgrade(&context);
        context.panel.set_refresher(move || {
            if let Some(context) = weak.upgrade() {
                context.refresh(&[]);
            }
        });
        owners.push(CONTEXT_ID.to_owned());
        context.panel.uncap(owners);
        context.refresh(&[]);
        let weak = Rc::downgrade(self);
        let shown = Rc::downgrade(&context);
        adw::prelude::AdwDialogExt::connect_closed(context.panel.dialog(), move |_| {
            let Some(inner) = weak.upgrade() else { return };
            let mut open = inner.images.context.borrow_mut();
            if open
                .as_ref()
                .is_some_and(|c| std::ptr::eq(Rc::as_ptr(c), shown.as_ptr()))
            {
                *open = None;
            }
        });
        if !self.present_dialog(context.panel.dialog()) {
            return;
        }
        context.panel.show_step(&item);
        let before = self.images.context.replace(Some(context));
        if let Some(before) = before {
            adw::prelude::AdwDialogExt::close(before.panel.dialog());
        }
    }

    /// A card of the stored part was used: it folds and shows its images; nothing in it is
    /// answered, and no file is opened from it.
    fn stored_context_row(self: &Rc<Self>, context: &Rc<StoredContext>, event: RowEvent) {
        const NO_FILES: &str = "Files are not opened from an earlier part of the history.";
        match event {
            RowEvent::Toggle { id, expanded } => {
                context.model.borrow_mut().set_expanded(&id, expanded);
                context.refresh(&[id]);
            }
            RowEvent::OpenImage { item, image } => {
                let from = context.panel.dialog().clone().upcast();
                let place = OpenedFrom {
                    item: &item,
                    ..place_of(&context.of)
                };
                self.open_image(&from, place, &image);
            }
            RowEvent::LoadDiff { id } => context.panel.show_diff(
                &id,
                &Err("The diff is not available in an earlier part of the history.".to_owned()),
            ),
            RowEvent::OpenDiff { .. }
            | RowEvent::OpenEditor { .. }
            | RowEvent::OpenLocation { .. } => self.worker_notice(NO_FILES),
            RowEvent::Approve { .. }
            | RowEvent::Answer { .. }
            | RowEvent::Form { .. }
            | RowEvent::QuickReply { .. }
            | RowEvent::DismissQuickReplies
            | RowEvent::StopQuickReplies
            | RowEvent::ShowChanges
            | RowEvent::ReviewComment(_) => {}
        }
    }

    /// The open stored part's panel, if one is (tests).
    #[cfg(test)]
    pub(super) fn stored_context(&self) -> Option<Rc<SubagentPanel>> {
        self.images
            .context
            .borrow()
            .as_ref()
            .map(|c| c.panel.clone())
    }
}
