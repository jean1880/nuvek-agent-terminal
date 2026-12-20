#![cfg_attr(test, allow(dead_code))]

use std::cell::{Cell, RefCell};

use agent_core::adapter::Driver;
use gtk4::gdk::subclass::prelude::*;
use gtk4::prelude::*;
use gtk4::{gdk, gdk_pixbuf, gio, glib};
use tracing::{debug, warn};

pub const RESOURCE_PATH: &str = "/ca/nuvek/AgentTerminal/icons";

pub const APP_ART: &str = "/ca/nuvek/AgentTerminal/art/ca.nuvek.AgentTerminal.svg";
pub const APP_ART_BARE: &str = "/ca/nuvek/AgentTerminal/art/ca.nuvek.AgentTerminal.svg#bare";
const BARE_SUFFIX: &str = "#bare";

thread_local! {
    static HERO_TINT: RefCell<String> = RefCell::new("#c8c8ff".to_owned());
}

/// Draws symbolic heroes built from now on in `hex`.
pub fn set_hero_tint(hex: String) {
    HERO_TINT.with(|tint| *tint.borrow_mut() = hex);
}

const SVG_INK: &str = "#2e3436";

#[cfg(test)]
pub const CLAUDE_ICON: &str = "agent-claude-symbolic";
#[cfg(test)]
pub const AGY_ICON: &str = "agent-agy-symbolic";
pub const CODEX_ICON: &str = "agent-codex-symbolic";
#[cfg(test)]
pub const LOCAL_ICON: &str = "agent-local-symbolic";
pub const THINKING_ICON: &str = "agent-thinking-symbolic";
pub const MCP_ICON: &str = "agent-mcp-symbolic";
pub const SUBAGENT_ICON: &str = "agent-subagent-symbolic";
#[cfg(test)]
pub const APP_ICON: &str = "ca.nuvek.AgentTerminal-symbolic";
pub const APP_ICON_COLOUR: &str = "ca.nuvek.AgentTerminal";
pub const COMPACT_ICON: &str = "agent-compact-symbolic";
pub const WORKTREE_ICON: &str = "agent-worktree-symbolic";
pub const CHECKPOINT_ICON: &str = "agent-checkpoint-symbolic";
pub const EXTERNAL_ICON: &str = "agent-external-symbolic";
pub const PULL_REQUEST_ICON: &str = "agent-pull-request-symbolic";
pub const POP_OUT_ICON: &str = "agent-pop-out-symbolic";
pub const GIT_ICON: &str = "agent-git-symbolic";
pub const CHANGES_PANEL_ICON: &str = "at-sidebar-show-right-symbolic";
pub const PIN_ICON: &str = "agent-pin-symbolic";

#[cfg(test)]
pub const ICONS: &[&str] = &[
    COMPACT_ICON,
    WORKTREE_ICON,
    CHECKPOINT_ICON,
    EXTERNAL_ICON,
    PULL_REQUEST_ICON,
    POP_OUT_ICON,
    GIT_ICON,
    PIN_ICON,
    CLAUDE_ICON,
    AGY_ICON,
    CODEX_ICON,
    LOCAL_ICON,
    THINKING_ICON,
    MCP_ICON,
    SUBAGENT_ICON,
    APP_ICON,
];

/// The brand mark for the agent a thread drives.
pub fn brand_icon(driver: Driver) -> &'static str {
    driver.info().brand_icon
}

/// Returns the brand mark of a driver as an icon.
pub fn driver_icon(driver: Driver) -> gio::Icon {
    match driver {
        Driver::Codex => codex_icon(),
        other => gio::ThemedIcon::new(brand_icon(other)).upcast(),
    }
}

/// Returns the Codex mark.
pub fn codex_icon() -> gio::Icon {
    let custom = glib::user_data_dir().join("agent-terminal/brand/codex.svg");
    if custom.is_file() {
        gio::FileIcon::new(&gio::File::for_path(custom)).upcast()
    } else {
        gio::ThemedIcon::new(CODEX_ICON).upcast()
    }
}

/// Registers the bundled icons with the default display's icon theme.
pub fn register() -> bool {
    if let Err(err) = gio::resources_register_include!("icons.gresource") {
        warn!("Could not register the bundled icon resource: {err}");
        return false;
    }
    let Some(display) = gdk::Display::default() else {
        warn!("No display; bundled icons not added to an icon theme");
        return false;
    };
    gtk4::IconTheme::for_display(&display).add_resource_path(RESOURCE_PATH);
    debug!("Bundled icons registered under {RESOURCE_PATH}");
    true
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct HeroPaintable {
        pub texture: RefCell<Option<gdk::Texture>>,
        pub logical_px: Cell<i32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for HeroPaintable {
        const NAME: &'static str = "AgentTerminalHeroPaintable";
        type Type = super::HeroPaintable;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for HeroPaintable {}

    impl PaintableImpl for HeroPaintable {
        fn flags(&self) -> gdk::PaintableFlags {
            gdk::PaintableFlags::STATIC_SIZE
        }
        fn intrinsic_width(&self) -> i32 {
            self.logical_px.get()
        }
        fn intrinsic_height(&self) -> i32 {
            self.logical_px.get()
        }
        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            let (Some(texture), Some(snapshot)) = (
                self.texture.borrow().clone(),
                snapshot.downcast_ref::<gtk4::Snapshot>(),
            ) else {
                return;
            };
            snapshot.append_texture(
                &texture,
                &gtk4::graphene::Rect::new(0.0, 0.0, width as f32, height as f32),
            );
        }
    }
}

glib::wrapper! {
    /// A square paintable that shows an SVG rasterised at exactly its device size.
    pub struct HeroPaintable(ObjectSubclass<imp::HeroPaintable>) @implements gdk::Paintable;
}

/// Returns the SVG for `source`.
fn hero_svg(source: &str) -> Option<glib::Bytes> {
    let lookup = |path: &str| gio::resources_lookup_data(path, gio::ResourceLookupFlags::NONE).ok();
    if let Some(path) = source.strip_suffix(BARE_SUFFIX) {
        let bare = without_cursor_dots(&String::from_utf8_lossy(&lookup(path)?));
        return Some(glib::Bytes::from_owned(bare.into_bytes()));
    }
    if source.starts_with('/') {
        return lookup(source);
    }
    ["actions", "apps"].iter().find_map(|context| {
        let bytes = lookup(&format!("{RESOURCE_PATH}/scalable/{context}/{source}.svg"))?;
        let svg =
            HERO_TINT.with(|tint| String::from_utf8_lossy(&bytes).replace(SVG_INK, &tint.borrow()));
        Some(glib::Bytes::from_owned(svg.into_bytes()))
    })
}

/// Returns `svg` with every circle element removed.
fn without_cursor_dots(svg: &str) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(start) = rest.find("<circle") {
        out.push_str(&rest[..start]);
        match rest[start..].find("/>") {
            Some(end) => rest = &rest[start + end + 2..],
            None => {
                rest = &rest[start..];
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

impl HeroPaintable {
    /// Rasterises `source` at `logical_px * scale` device pixels.
    fn render(&self, source: &str, scale: i32) {
        let imp = self.imp();
        let device = (imp.logical_px.get() * scale.max(1)).max(1);
        let texture = hero_svg(source).and_then(|bytes| {
            let stream = gio::MemoryInputStream::from_bytes(&bytes);
            gdk_pixbuf::Pixbuf::from_stream_at_scale(
                &stream,
                device,
                device,
                true,
                gio::Cancellable::NONE,
            )
            .map_err(|err| warn!("Could not rasterise {source}: {err}"))
            .ok()
            .map(|pixbuf| gdk::Texture::for_pixbuf(&pixbuf))
        });
        imp.texture.replace(texture);
        self.invalidate_contents();
    }
}

/// Builds a crisp paintable for a large icon.
pub fn hero_paintable(
    source: &str,
    logical_px: i32,
    widget: &impl IsA<gtk4::Widget>,
) -> gdk::Paintable {
    let hero: HeroPaintable = glib::Object::new();
    hero.imp().logical_px.set(logical_px);
    hero.render(source, widget.scale_factor());
    let source = source.to_owned();
    widget.connect_notify_local(Some("scale-factor"), {
        let hero = hero.clone();
        move |widget, _| hero.render(&source, widget.scale_factor())
    });
    hero.upcast()
}

/// Sets a status page's icon from a bundled symbolic name.
pub fn set_status_icon(page: &adw::StatusPage, source: &str) {
    let px = if page.has_css_class("compact") {
        64
    } else {
        128
    };
    page.set_paintable(Some(&hero_paintable(source, px, page)));
}

#[cfg(test)]
mod tests {
    use super::*;

    const ART: &str = include_str!("../assets/ca.nuvek.AgentTerminal.svg");

    /// Tests that the bare art drops exactly the cursor dots.
    #[test]
    fn bare_art_drops_exactly_the_cursor_dots() {
        assert_eq!(
            ART.matches("<circle").count(),
            3,
            "the icon has three cursor dots"
        );
        use agent_core::adapter::Driver;
        let accent = |driver: Driver| driver.info().accent_hex;
        for (cx, fill) in [
            (64, accent(Driver::Claude)),
            (80, accent(Driver::Agy)),
            (96, accent(Driver::Codex)),
        ] {
            assert!(
                ART.contains(&format!(
                    "<circle cx=\"{cx}\" cy=\"66\" r=\"5.5\" fill=\"{fill}\"/>"
                )),
                "dot at {cx} moved or recoloured"
            );
        }
        let bare = without_cursor_dots(ART);
        assert!(!bare.contains("<circle"));
        assert!(bare.contains("<polyline"), "the prompt chevron stays");
        assert!(bare.trim_end().ends_with("</svg>"));
        assert_eq!(
            without_cursor_dots("a<circle"),
            "a<circle",
            "malformed input is kept"
        );
    }
}
