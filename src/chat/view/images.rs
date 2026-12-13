//! Images in a thread: one component draws them everywhere (the composer's tray, the user's
//! bubble, an agent's shown images, a tool card, its header strip) and one viewer opens them.
//!
//! Every tile takes its final size from the ref's dimensions before its texture arrives (a
//! skeleton until then), so nothing moves when it loads and the transcript's stick-to-bottom
//! scrolling stays put. A blob that cannot be read shows "Image unavailable" with the reason,
//! never an empty box. A tile draws a copy no larger than it shows
//! (`crate::attachments::thumbnail`), loaded off the main thread; only the viewer, a drag and Copy
//! Image read the whole image.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use agent_core::attachment::{AttachmentRef, Origin};
use gtk4::{gdk, gio, glib};

use super::cards::label;

/// Where a group is drawn, which sets its sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Inside the user's bubble.
    Bubble,
    /// Below an agent's tool card (`show_image`) or in its reply.
    Agent,
    /// Inside an expanded tool card.
    Card,
}

impl Place {
    /// The box one image is fitted in.
    fn single(self) -> (f64, f64) {
        match self {
            Place::Bubble => (360.0, 270.0),
            Place::Agent => (480.0, 360.0),
            Place::Card => (320.0, 240.0),
        }
    }

    /// A tile's side when there are several.
    fn tile(self) -> i32 {
        match self {
            Place::Bubble | Place::Card => 160,
            Place::Agent => 200,
        }
    }
}

/// `width`×`height` fitted inside `max` (never enlarged), at least 24 px a side.
pub fn fitted(width: u32, height: u32, max: (f64, f64)) -> (i32, i32) {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (max.0 / w).min(max.1 / h).min(1.0);
    let side = |v: f64| (v * scale).round().max(24.0) as i32;
    (side(w), side(h))
}

/// Columns of a grid of `n` images: two, or three for five (3 + 2).
pub fn columns(n: usize) -> i32 {
    if n == 5 {
        3
    } else {
        2
    }
}

/// Who a ref says put the image in the thread, as the viewer's subtitle ends.
pub fn from_whom(r: &AttachmentRef, agent: Option<&str>) -> String {
    match r.origin {
        Origin::User => "from you".to_owned(),
        Origin::AgentShown => format!("from {}", agent.unwrap_or("the agent")),
        Origin::ToolResult => "from a tool".to_owned(),
    }
}

/// [`from_whom`], and the sub-agent it happened in: "from a tool, in sub-agent reviewer".
pub fn source_text(r: &AttachmentRef, agent: Option<&str>, within: Option<&str>) -> String {
    let from = from_whom(r, agent);
    match within {
        Some(name) => format!("{from}, in sub-agent {name}"),
        None => from,
    }
}

/// A byte count as people read it ("1.2 MB", "84 KB").
pub fn human_size(bytes: u64) -> String {
    match bytes {
        b if b >= 1_000_000 => format!("{:.1} MB", b as f64 / 1_000_000.0),
        b if b >= 1_000 => format!("{} KB", (b + 500) / 1_000),
        b => format!("{b} B"),
    }
}

/// Opens image `r` (pressed in widget `from`) with the rest of its thread's images around it.
/// A tile given none opens the viewer on its own group (the composer's tray, a test).
pub type Open = Rc<dyn Fn(&gtk4::Widget, &AttachmentRef)>;

/// Goes to where the image at this place in the viewer's list sits ("Show in Conversation").
pub type Jump = Rc<dyn Fn(usize)>;

/// One image as the viewer steps through it.
#[derive(Debug, Clone, PartialEq)]
pub struct Viewed {
    pub image: AttachmentRef,
    /// Who showed it, by name, for "from …".
    pub agent: Option<String>,
    /// The sub-agent it came from, by name, when it was one.
    pub within: Option<String>,
    /// Whether the viewer can go to where it sits.
    pub placed: bool,
}

/// A group of images drawn at `place`. `agent` names who showed them, for the viewer; `open`
/// opens one among the thread's images rather than only this group's.
pub fn group(
    refs: &[AttachmentRef],
    place: Place,
    agent: Option<&str>,
    open: Option<&Open>,
) -> gtk4::Widget {
    let refs: Rc<[AttachmentRef]> = refs.into();
    let agent: Rc<Option<String>> = Rc::new(agent.map(str::to_owned));
    if refs.len() == 1 {
        let (w, h) = fitted(refs[0].width, refs[0].height, place.single());
        let tile = tile(&refs, 0, (w, h), gtk4::ContentFit::Contain, &agent, open);
        tile.add_css_class("image-group");
        tile.set_halign(gtk4::Align::Start);
        return tile.upcast();
    }
    let grid = gtk4::Grid::new();
    grid.add_css_class("image-group");
    grid.set_row_spacing(6);
    grid.set_column_spacing(6);
    grid.set_halign(gtk4::Align::Start);
    let cols = columns(refs.len());
    let side = place.tile();
    for i in 0..refs.len() {
        let t = tile(
            &refs,
            i,
            (side, side),
            gtk4::ContentFit::Cover,
            &agent,
            open,
        );
        let i = i32::try_from(i).unwrap_or(0);
        grid.attach(&t, i % cols, i / cols, 1, 1);
    }
    grid.update_property(&[gtk4::accessible::Property::Label(&format!(
        "{} images",
        refs.len()
    ))]);
    grid.upcast()
}

/// Up to three small thumbnails and "+N" for a collapsed tool card's header.
pub fn strip(refs: &[AttachmentRef], open: Option<&Open>) -> gtk4::Box {
    let refs: Rc<[AttachmentRef]> = refs.into();
    let agent = Rc::new(None);
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 3);
    row.add_css_class("image-strip");
    for i in 0..refs.len().min(3) {
        let t = tile(&refs, i, (24, 24), gtk4::ContentFit::Cover, &agent, open);
        t.add_css_class("thumb");
        row.append(&t);
    }
    if refs.len() > 3 {
        row.append(&label(&format!("+{}", refs.len() - 3), &["image-more"]));
    }
    row
}

/// The pixels of an image's short side a tile of `size` draws at `scale`: enough to cover
/// the tile, and, for a strip of an image (its long side is held to four times this), to keep the
/// long side sharp.
fn tile_edge(r: &AttachmentRef, size: (i32, i32), scale: i32) -> u32 {
    let (width, height) = (r.width.max(1), r.height.max(1));
    let (w, h) = (size.0.max(1).unsigned_abs(), size.1.max(1).unsigned_abs());
    // The scale that makes the image cover the tile.
    let cover = (f64::from(w) / f64::from(width)).max(f64::from(h) / f64::from(height));
    let short = f64::from(width.min(height)) * cover;
    let long = f64::from(w.max(h)) / 4.0;
    (f64::from(scale.max(1)) * short.max(long)).ceil().max(1.0) as u32
}

/// One image at `size`: a skeleton until its texture arrives, then the picture or the
/// unavailable state. Clicks and Enter open the viewer; a right click opens its menu; it drags
/// out as an image.
pub fn tile(
    refs: &Rc<[AttachmentRef]>,
    index: usize,
    size: (i32, i32),
    fit: gtk4::ContentFit,
    agent: &Rc<Option<String>>,
    open: Option<&Open>,
) -> gtk4::Overlay {
    let r = refs[index].clone();
    let frame = gtk4::Overlay::new();
    frame.add_css_class("image-tile");
    frame.add_css_class("loading");
    frame.set_size_request(size.0, size.1);
    frame.set_overflow(gtk4::Overflow::Hidden);
    frame.set_focusable(true);
    frame.set_tooltip_text(Some(&format!(
        "{}{} × {} · {}",
        r.name
            .as_deref()
            .map(|n| format!("{n} · "))
            .unwrap_or_default(),
        r.width,
        r.height,
        human_size(r.bytes)
    )));
    frame.update_property(&[gtk4::accessible::Property::Label(&format!(
        "{}, {}",
        r.accessible_label(),
        from_whom(&r, agent.as_deref())
    ))]);
    let picture = gtk4::Picture::new();
    picture.set_content_fit(fit);
    picture.set_can_shrink(true);
    picture.set_size_request(size.0, size.1);
    // A picture asks for its image's own size; the size request is only a minimum. Two clamps
    // hold it to the reserved box both ways, so a tile is the same size loading and loaded.
    let clamp = |orientation, max: i32, child: &gtk4::Widget| {
        let c = adw::Clamp::new();
        c.set_orientation(orientation);
        c.set_maximum_size(max);
        c.set_tightening_threshold(max);
        c.set_child(Some(child));
        c
    };
    let tall = clamp(gtk4::Orientation::Vertical, size.1, picture.upcast_ref());
    let wide = clamp(gtk4::Orientation::Horizontal, size.0, tall.upcast_ref());
    frame.set_child(Some(&wide));
    let wanted = r.clone();

    glib::spawn_future_local(glib::clone!(
        #[weak]
        frame,
        #[weak]
        picture,
        async move {
            // Read here, not as the tile is made: the caller has attached it by now, and until
            // then GTK answers with the first monitor's scale, not its window's.
            let edge = tile_edge(&wanted, size, frame.scale_factor());
            let loaded = crate::attachments::thumbnail(&wanted, edge).await;
            match loaded {
                Ok(t) => picture.set_paintable(Some(&t)),
                Err(why) => {
                    let gone = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
                    gone.add_css_class("image-unavailable");
                    gone.set_valign(gtk4::Align::Center);
                    gone.set_halign(gtk4::Align::Center);
                    gone.append(&gtk4::Image::from_icon_name("at-image-missing-symbolic"));
                    if frame.width_request() >= 96 {
                        gone.append(&label("Image unavailable", &["dim-label"]));
                    }
                    frame.add_overlay(&gone);
                    frame.set_tooltip_text(Some(&format!("Image unavailable: {why}")));
                }
            }
            frame.remove_css_class("loading");
        }
    ));

    let open: Rc<dyn Fn(&gtk4::Overlay)> = {
        let (refs, agent, thread) = (refs.clone(), agent.clone(), open.cloned());
        Rc::new(move |from: &gtk4::Overlay| match &thread {
            Some(open) => open(from.upcast_ref(), &refs[index]),
            None => open_viewer(from, viewed(&refs, agent.as_deref()), index, None),
        })
    };
    let click = gtk4::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    click.connect_released(glib::clone!(
        #[weak]
        frame,
        #[strong]
        open,
        move |g, _, _, _| {
            g.set_state(gtk4::EventSequenceState::Claimed);
            open(&frame);
        }
    ));
    frame.add_controller(click);
    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        frame,
        #[strong]
        open,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, _| match key {
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::space => {
                open(&frame);
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    ));
    frame.add_controller(keys);
    let menu_click = gtk4::GestureClick::new();
    menu_click.set_button(gdk::BUTTON_SECONDARY);
    menu_click.connect_pressed(glib::clone!(
        #[weak]
        frame,
        #[strong]
        refs,
        #[strong]
        open,
        move |g, _, x, y| {
            g.set_state(gtk4::EventSequenceState::Claimed);
            context_menu(&frame, &refs[index], &open, (x, y));
        }
    ));
    frame.add_controller(menu_click);
    let drag = gtk4::DragSource::new();
    drag.set_actions(gdk::DragAction::COPY);
    let dragged = r.clone();
    drag.connect_prepare(glib::clone!(
        #[weak]
        picture,
        #[upgrade_or]
        None,
        move |source, _, _| {
            // Nothing drawn (still loading, or unavailable): nothing to drag.
            let shown = picture.paintable()?;
            source.set_icon(Some(&shown), 0, 0);
            Some(crate::attachments::drag_content(&dragged))
        }
    ));
    frame.add_controller(drag);
    frame
}

/// The image menu: Open, Copy Image, Save As….
fn context_menu(
    from: &gtk4::Overlay,
    r: &AttachmentRef,
    open_viewer: &Rc<dyn Fn(&gtk4::Overlay)>,
    at: (f64, f64),
) {
    let popover = gtk4::Popover::new();
    popover.set_has_arrow(false);
    popover.add_css_class("menu");
    let list = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    let item = |text: &str| {
        let b = gtk4::Button::with_label(text);
        b.add_css_class("flat");
        b.add_css_class("image-menu-item");
        if let Some(l) = b.child().and_downcast::<gtk4::Label>() {
            l.set_xalign(0.0);
        }
        list.append(&b);
        b
    };
    let open = item("Open");
    let copy = item("Copy Image");
    let save = item("Save As…");
    popover.set_child(Some(&list));
    popover.set_parent(from);
    popover.set_pointing_to(Some(&gdk::Rectangle::new(at.0 as i32, at.1 as i32, 1, 1)));
    // The tile can go while its menu is open (its card rebuilt as more images arrive): the
    // menu closes with it rather than outlive it.
    let unmapped = from.connect_unmap(glib::clone!(
        #[weak]
        popover,
        move |_| {
            popover.popdown();
            // At once: a tile removed by a rebuild is disposed in the same call, and must not
            // still hold its menu then.
            if popover.parent().is_some() {
                popover.unparent();
            }
        }
    ));
    let handler = RefCell::new(Some(unmapped));
    popover.connect_closed(glib::clone!(
        #[weak]
        from,
        move |p| {
            if let Some(id) = handler.borrow_mut().take() {
                from.disconnect(id);
            }
            // Unparented once closed: a popover must not outlive its menu.
            let p = p.clone();
            glib::idle_add_local_once(move || {
                if p.parent().is_some() {
                    p.unparent();
                }
            });
        }
    ));
    open.connect_clicked(glib::clone!(
        #[weak]
        popover,
        #[weak]
        from,
        #[strong]
        open_viewer,
        move |_| {
            popover.popdown();
            open_viewer(&from);
        }
    ));
    let r = r.clone();
    copy.connect_clicked(glib::clone!(
        #[weak]
        popover,
        #[weak]
        from,
        #[strong]
        r,
        move |_| {
            popover.popdown();
            let r = r.clone();
            glib::spawn_future_local(async move {
                match crate::attachments::texture(&r).await {
                    Ok(t) => {
                        from.clipboard().set_texture(&t);
                        toast(&from, "Image copied");
                    }
                    Err(why) => toast(&from, &format!("Couldn't copy the image: {why}")),
                }
            });
        }
    ));
    save.connect_clicked(glib::clone!(
        #[weak]
        popover,
        #[weak]
        from,
        move |_| {
            popover.popdown();
            save_as(&from, &r);
        }
    ));
    popover.popup();
}

/// A toast over the transcript (or the viewer) `from` sits in; nothing when there is none.
fn toast(from: &impl IsA<gtk4::Widget>, text: &str) {
    if let Some(overlay) = from
        .ancestor(adw::ToastOverlay::static_type())
        .and_downcast::<adw::ToastOverlay>()
    {
        overlay.add_toast(adw::Toast::new(text));
    }
}

/// The name Save As… suggests: the image's own name, else `image-<short id>`, with the stored
/// file's extension.
pub fn suggested_name(r: &AttachmentRef) -> String {
    let ext = AttachmentRef::extension_for(&r.mime).unwrap_or("png");
    let stem = r
        .name
        .as_deref()
        .map(|n| {
            std::path::Path::new(n)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("image-{}", &r.id[..r.id.len().min(8)]));
    format!("{stem}.{ext}")
}

/// Asks where to save the stored copy of `r`, then writes it there off the main thread.
fn save_as(from: &impl IsA<gtk4::Widget>, r: &AttachmentRef) {
    let dialog = gtk4::FileDialog::new();
    dialog.set_title("Save Image");
    dialog.set_initial_name(Some(&suggested_name(r)));
    let window = from.root().and_downcast::<gtk4::Window>();
    let from = from.clone().upcast::<gtk4::Widget>();
    let r = r.clone();
    glib::spawn_future_local(async move {
        let Ok(file) = dialog.save_future(window.as_ref()).await else {
            return; // Cancelled.
        };
        let Some(path) = file.path() else {
            toast(&from, "That place can't be written to");
            return;
        };
        let result = gio::spawn_blocking(move || -> Result<(), String> {
            let store = crate::attachments::blob_store().ok_or("no data folder")?;
            let bytes = store.read(&r).map_err(|e| e.to_string())?;
            std::fs::write(&path, bytes).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|_| Err("the save failed".to_owned()));
        match result {
            Ok(()) => toast(&from, "Image saved"),
            Err(why) => toast(&from, &format!("Couldn't save the image: {why}")),
        }
    });
}

/// Opens the stored image in the user's image viewer, through a private copy.
fn open_externally(from: &impl IsA<gtk4::Widget>, r: &AttachmentRef) {
    let window = from.root().and_downcast::<gtk4::Window>();
    let from = from.clone().upcast::<gtk4::Widget>();
    let r = r.clone();
    glib::spawn_future_local(async move {
        let copy = gio::spawn_blocking(move || crate::attachments::private_copy(&r))
            .await
            .unwrap_or_else(|_| Err("the copy failed".to_owned()));
        match copy {
            Ok(path) => {
                let launcher = gtk4::FileLauncher::new(Some(&gio::File::for_path(path)));
                let from = from.clone();
                launcher.launch(window.as_ref(), gio::Cancellable::NONE, move |res| {
                    if let Err(e) = res {
                        toast(&from, &format!("Couldn't open the image: {e}"));
                    }
                });
            }
            Err(why) => toast(&from, &format!("Couldn't open the image: {why}")),
        }
    });
}

/// A group's images as the viewer steps through them, all from `agent`, in no item.
pub fn viewed(refs: &[AttachmentRef], agent: Option<&str>) -> Rc<[Viewed]> {
    refs.iter()
        .map(|r| Viewed {
            image: r.clone(),
            agent: agent.map(str::to_owned),
            within: None,
            placed: false,
        })
        .collect()
}

/// Where a step of `delta` from `current` lands among `len` images: `Home`/`End` are
/// `isize::MIN`/`isize::MAX`. `None` when it would leave the list or stay put.
pub fn stepped(current: usize, delta: isize, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let target = match delta {
        isize::MIN => 0,
        isize::MAX => len - 1,
        d => {
            let i = current as isize + d;
            if i < 0 || i as usize >= len {
                return None;
            }
            i as usize
        }
    };
    (target != current).then_some(target)
}

/// The viewer: the image fitted to the window (a click or Z shows it at 100 %), the others a
/// Left/Right away (Home and End: the first and last), and Copy Image, Save As… and Open in
/// Image Viewer in its header. Given `jump`, an image in a transcript item offers Show in
/// Conversation, which closes the viewer and goes there. Closes on Escape or a click outside,
/// as every dialog does.
pub fn open_viewer(
    from: &impl IsA<gtk4::Widget>,
    images: Rc<[Viewed]>,
    index: usize,
    jump: Option<Jump>,
) {
    if images.is_empty() {
        return;
    }
    let dialog = adw::Dialog::new();
    dialog.add_css_class("image-viewer");
    dialog.set_content_width(960);
    dialog.set_content_height(720);
    let title = adw::WindowTitle::new("", "");
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&title));
    let button = |icon: &str, tip: &str| {
        let b = gtk4::Button::from_icon_name(icon);
        b.set_tooltip_text(Some(tip));
        b.update_property(&[gtk4::accessible::Property::Label(tip)]);
        b
    };
    let copy = button("at-edit-copy-symbolic", "Copy Image");
    let save = button("at-document-save-symbolic", "Save As…");
    let external = button("agent-external-symbolic", "Open in Image Viewer");
    let zoom = gtk4::ToggleButton::new();
    zoom.set_icon_name("at-zoom-original-symbolic");
    zoom.set_tooltip_text(Some("Actual Size (Z)"));
    zoom.update_property(&[gtk4::accessible::Property::Label("Actual size")]);
    let locate = gtk4::Button::with_label("Show in Conversation");
    locate.set_tooltip_text(Some(
        "Close the viewer and go to the message this image is in",
    ));
    locate.set_visible(false);
    header.pack_end(&external);
    header.pack_end(&save);
    header.pack_end(&copy);
    header.pack_start(&zoom);
    header.pack_start(&locate);

    let picture = gtk4::Picture::new();
    picture.set_content_fit(gtk4::ContentFit::Contain);
    picture.set_can_shrink(true);
    picture.add_css_class("image-viewer-picture");
    let scroller = gtk4::ScrolledWindow::new();
    scroller.set_child(Some(&picture));
    scroller.set_vexpand(true);
    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&scroller));
    let nav = |icon: &str, tip: &str, align: gtk4::Align| {
        let b = button(icon, tip);
        b.add_css_class("circular");
        b.add_css_class("osd");
        b.set_halign(align);
        b.set_valign(gtk4::Align::Center);
        b.set_margin_start(12);
        b.set_margin_end(12);
        overlay.add_overlay(&b);
        b
    };
    let prev = nav(
        "at-go-previous-symbolic",
        "Previous Image",
        gtk4::Align::Start,
    );
    let next = nav("at-go-next-symbolic", "Next Image", gtk4::Align::End);
    let counter = label("", &["image-counter", "osd"]);
    counter.set_halign(gtk4::Align::Center);
    counter.set_valign(gtk4::Align::End);
    counter.set_margin_bottom(12);
    overlay.add_overlay(&counter);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&overlay));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&toasts));
    dialog.set_child(Some(&toolbar));

    let current = Rc::new(Cell::new(index.min(images.len() - 1)));
    let shown: Rc<RefCell<Option<gdk::Texture>>> = Rc::default();
    let has_jump = jump.is_some();
    let show = {
        let (images, current, shown) = (images.clone(), current.clone(), shown.clone());
        // Weak: the buttons hold `step`, which holds this; strong widgets here would be a cycle
        // that keeps every viewer (and its texture) alive after it closes.
        let (title, picture, prev, next, counter, locate) = (
            title.downgrade(),
            picture.downgrade(),
            prev.downgrade(),
            next.downgrade(),
            counter.downgrade(),
            locate.downgrade(),
        );
        Rc::new(move || {
            let (Some(title), Some(picture), Some(prev), Some(next), Some(counter), Some(locate)) = (
                title.upgrade(),
                picture.upgrade(),
                prev.upgrade(),
                next.upgrade(),
                counter.upgrade(),
                locate.upgrade(),
            ) else {
                return;
            };
            let i = current.get();
            let seen = &images[i];
            let r = seen.image.clone();
            let heading = r.name.clone().unwrap_or_else(|| "Image".to_owned());
            title.set_title(&heading);
            title.set_subtitle(&format!(
                "{} × {} · {} · {}",
                r.width,
                r.height,
                human_size(r.bytes),
                source_text(&r, seen.agent.as_deref(), seen.within.as_deref())
            ));
            locate.set_visible(has_jump && seen.placed);
            let many = images.len() > 1;
            prev.set_visible(many);
            next.set_visible(many);
            counter.set_visible(many);
            prev.set_sensitive(i > 0);
            next.set_sensitive(i + 1 < images.len());
            counter.set_text(&format!("{} of {}", i + 1, images.len()));
            picture.set_paintable(None::<&gdk::Paintable>);
            picture.update_property(&[gtk4::accessible::Property::Label(&r.accessible_label())]);
            *shown.borrow_mut() = None;
            let (picture, shown, current) = (picture.downgrade(), shown.clone(), current.clone());
            glib::spawn_future_local(async move {
                let loaded = crate::attachments::texture(&r).await;
                // A later image may have been chosen meanwhile, or the viewer closed.
                let Some(picture) = picture.upgrade() else {
                    return;
                };
                if current.get() != i {
                    return;
                }
                match loaded {
                    Ok(t) => {
                        picture.set_paintable(Some(&t));
                        *shown.borrow_mut() = Some(t);
                    }
                    Err(why) => picture.update_property(&[gtk4::accessible::Property::Label(
                        &format!("Image unavailable: {why}"),
                    )]),
                }
            });
        })
    };
    let step = {
        let (current, len, show) = (current.clone(), images.len(), show.clone());
        Rc::new(move |delta: isize| {
            if let Some(i) = stepped(current.get(), delta, len) {
                current.set(i);
                show();
            }
        })
    };
    if let Some(jump) = jump {
        locate.connect_clicked(glib::clone!(
            #[weak]
            dialog,
            #[strong]
            current,
            move |_| {
                dialog.close();
                jump(current.get());
            }
        ));
    }
    prev.connect_clicked(glib::clone!(
        #[strong]
        step,
        move |_| step(-1)
    ));
    next.connect_clicked(glib::clone!(
        #[strong]
        step,
        move |_| step(1)
    ));
    let set_zoom = glib::clone!(
        #[weak]
        picture,
        move |actual: bool| {
            picture.set_can_shrink(!actual);
            picture.set_halign(if actual {
                gtk4::Align::Start
            } else {
                gtk4::Align::Fill
            });
        }
    );
    zoom.connect_toggled(glib::clone!(
        #[strong]
        set_zoom,
        move |z| set_zoom(z.is_active())
    ));
    let click = gtk4::GestureClick::new();
    click.connect_released(glib::clone!(
        #[weak]
        zoom,
        move |_, n, _, _| {
            if n == 1 {
                zoom.set_active(!zoom.is_active());
            }
        }
    ));
    picture.add_controller(click);
    let keys = gtk4::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        zoom,
        #[strong]
        step,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, _| match key {
            gdk::Key::Left | gdk::Key::KP_Left => {
                step(-1);
                glib::Propagation::Stop
            }
            gdk::Key::Right | gdk::Key::KP_Right => {
                step(1);
                glib::Propagation::Stop
            }
            gdk::Key::Home | gdk::Key::KP_Home => {
                step(isize::MIN);
                glib::Propagation::Stop
            }
            gdk::Key::End | gdk::Key::KP_End => {
                step(isize::MAX);
                glib::Propagation::Stop
            }
            gdk::Key::z | gdk::Key::Z => {
                zoom.set_active(!zoom.is_active());
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    ));
    dialog.add_controller(keys);
    copy.connect_clicked(glib::clone!(
        #[weak]
        toasts,
        #[strong]
        shown,
        move |b| match shown.borrow().as_ref() {
            Some(t) => {
                b.clipboard().set_texture(t);
                toasts.add_toast(adw::Toast::new("Image copied"));
            }
            None => toasts.add_toast(adw::Toast::new("The image isn't loaded yet")),
        }
    ));
    save.connect_clicked(glib::clone!(
        #[weak]
        toasts,
        #[strong]
        images,
        #[strong]
        current,
        move |_| save_as(&toasts, &images[current.get()].image)
    ));
    external.connect_clicked(glib::clone!(
        #[weak]
        toasts,
        #[strong]
        images,
        #[strong]
        current,
        move |_| open_externally(&toasts, &images[current.get()].image)
    ));
    show();
    dialog.present(Some(from.as_ref()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::attachment::AttachmentKind;

    fn r(name: Option<&str>, w: u32, h: u32, origin: Origin) -> AttachmentRef {
        AttachmentRef {
            id: "ab".repeat(32),
            kind: AttachmentKind::Image,
            mime: "image/jpeg".into(),
            width: w,
            height: h,
            bytes: 1_234_567,
            name: name.map(str::to_owned),
            origin,
        }
    }

    #[test]
    fn a_tile_reserves_its_fitted_size_and_never_enlarges() {
        assert_eq!(fitted(1280, 720, (360.0, 270.0)), (360, 203));
        assert_eq!(fitted(720, 1280, (360.0, 270.0)), (152, 270));
        assert_eq!(fitted(100, 50, (360.0, 270.0)), (100, 50));
        // A sliver still gets a clickable tile.
        assert_eq!(fitted(4000, 10, (360.0, 270.0)), (360, 24));
        assert_eq!(columns(2), 2);
        assert_eq!(columns(4), 2);
        assert_eq!(columns(5), 3);
    }

    #[test]
    fn the_viewer_steps_within_the_list_and_home_and_end_reach_its_ends() {
        assert_eq!(stepped(0, 1, 3), Some(1));
        assert_eq!(stepped(2, 1, 3), None);
        assert_eq!(stepped(0, -1, 3), None);
        assert_eq!(stepped(1, isize::MIN, 3), Some(0));
        assert_eq!(stepped(1, isize::MAX, 3), Some(2));
        // Already there: nothing to redraw.
        assert_eq!(stepped(2, isize::MAX, 3), None);
        assert_eq!(stepped(0, isize::MIN, 3), None);
        assert_eq!(stepped(0, 1, 0), None);
        let refs = [r(None, 1, 1, Origin::AgentShown)];
        let seen = viewed(&refs, Some("Codex"));
        assert_eq!(seen[0].agent.as_deref(), Some("Codex"));
        assert!(!seen[0].placed);
    }

    #[test]
    fn the_viewer_says_whose_image_and_how_big() {
        assert_eq!(from_whom(&r(None, 1, 1, Origin::User), None), "from you");
        assert_eq!(
            from_whom(&r(None, 1, 1, Origin::AgentShown), Some("Claude")),
            "from Claude"
        );
        assert_eq!(
            from_whom(&r(None, 1, 1, Origin::ToolResult), None),
            "from a tool"
        );
        assert_eq!(
            source_text(&r(None, 1, 1, Origin::ToolResult), None, Some("reviewer")),
            "from a tool, in sub-agent reviewer"
        );
        assert_eq!(human_size(1_234_567), "1.2 MB");
        assert_eq!(human_size(84_200), "84 KB");
        assert_eq!(human_size(12), "12 B");
    }

    #[test]
    fn save_as_suggests_a_plain_name_with_the_stored_extension() {
        assert_eq!(
            suggested_name(&r(Some("Screenshot 2026.png"), 1, 1, Origin::User)),
            "Screenshot 2026.jpg"
        );
        assert_eq!(
            suggested_name(&r(None, 1, 1, Origin::User)),
            "image-abababab.jpg"
        );
    }

    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_a_tile_holds_a_small_copy_and_drags_the_stored_image() {
        let ctx = crate::testutil::native_init();
        let store = crate::attachments::blob_store().expect("a data folder");
        let pixels = [200, 80, 80, 255].repeat(2000 * 1500);
        let image = store
            .ingest_rgba(2000, 1500, pixels, None, Origin::User)
            .expect("stored")
            .meta;
        let refs: Rc<[AttachmentRef]> = vec![image.clone()].into();
        let tile = tile(
            &refs,
            0,
            (160, 160),
            gtk4::ContentFit::Cover,
            &Rc::new(None),
            None,
        );
        assert!(crate::testutil::pump_until(&ctx, 10, || !tile.has_css_class("loading")));
        let picture: gtk4::Picture =
            crate::testutil::find_first(tile.upcast_ref()).expect("picture");
        let shown = picture.paintable().expect("drawn");
        // Covers 160 px at the display's own scale, and no more of the 2000 × 1500 stored.
        assert_eq!(tile.scale_factor(), 1, "the test display");
        assert_eq!(
            (shown.intrinsic_width(), shown.intrinsic_height()),
            (213, 160)
        );
        assert!(prepared(&tile).is_some(), "drags once drawn");

        // A drag reads the image only when a drop asks, and gives the stored bytes.
        let content = crate::attachments::drag_content(&image);
        assert!(content.formats().contain_mime_type("image/png"));
        assert!(content.formats().contain_mime_type(&image.mime));
        let out = gio::MemoryOutputStream::new_resizable();
        ctx.block_on(content.write_mime_type_future(&image.mime, &out, glib::Priority::DEFAULT))
            .expect("written");
        out.close(gio::Cancellable::NONE).expect("closed");
        assert_eq!(
            out.steal_as_bytes().as_ref(),
            store.read(&image).expect("stored").as_slice()
        );
    }

    /// What a drag from `tile` would carry.
    fn prepared(tile: &gtk4::Overlay) -> Option<gdk::ContentProvider> {
        let controllers = tile.observe_controllers();
        let drag = (0..controllers.n_items())
            .find_map(|i| controllers.item(i).and_downcast::<gtk4::DragSource>())
            .expect("a drag source");
        drag.emit_by_name("prepare", &[&0.0f64, &0.0f64])
    }

    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_an_unavailable_tile_drags_nothing() {
        let ctx = crate::testutil::native_init();
        let refs: Rc<[AttachmentRef]> = vec![r(None, 40, 40, Origin::User)].into();
        let tile = tile(
            &refs,
            0,
            (160, 160),
            gtk4::ContentFit::Cover,
            &Rc::new(None),
            None,
        );
        assert!(prepared(&tile).is_none(), "still loading");
        assert!(crate::testutil::pump_until(&ctx, 10, || !tile.has_css_class("loading")));
        assert!(prepared(&tile).is_none(), "no such image");
    }
}
