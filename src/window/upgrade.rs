use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use agent_kit::store::{needs_upgrade, Store, StoreError, UpgradeStep};
use gtk4::glib;
use tracing::{error, info};

use super::{imp, loading};

const SHOWN_AT_LEAST: Duration = Duration::from_millis(1200);
const DRAW_WAIT: Duration = Duration::from_secs(3);
const NOTE: &str = "This happens once after an update. Your threads open when it is done.";

type Then = Box<dyn FnOnce(&adw::Application)>;

/// The upgrade under way: its window, its status line and what waits for it.
struct Running {
    window: adw::ApplicationWindow,
    status: gtk4::Label,
    then: Vec<Then>,
}

thread_local! {
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
    static CHECKED: Cell<bool> = const { Cell::new(false) };
}

/// Brings the upgrade's window forward, returning whether one is under way.
pub(crate) fn present_running() -> bool {
    let window = RUNNING.with(|r| r.borrow().as_ref().map(|r| r.window.clone()));
    if let Some(window) = &window {
        window.present();
    }
    window.is_some()
}

/// Runs `then` once the thread store has been upgraded, tried once a process, behind a splash.
pub(crate) fn when_store_ready(
    app: &adw::Application,
    then: impl FnOnce(&adw::Application) + 'static,
) {
    let path = if CHECKED.replace(true) {
        None
    } else {
        imp::store_file()
    };
    when_ready_at(app, path, Box::new(then));
}

fn when_ready_at(app: &adw::Application, path: Option<PathBuf>, then: Then) {
    if present_running() {
        RUNNING.with(|r| {
            if let Some(running) = r.borrow_mut().as_mut() {
                running.then.push(then);
            }
        });
        return;
    }
    match path.filter(|path| needs_upgrade(path)) {
        Some(path) => begin(app, path, then),
        None => then(app),
    }
}

/// Shows the splash and starts the upgrade once it has been drawn.
fn begin(app: &adw::Application, path: PathBuf, then: Then) {
    info!("store upgrade: showing the splash first");
    let config = crate::config::TerminalConfig::load();
    crate::palette::apply(config.theme, config.theme_pair());
    crate::style::set_text_scale(config.font_scale);
    let (splash, status) = loading::upgrade_splash(&UpgradeStep::Waiting.says(), NOTE);
    let content = adw::ToolbarView::new();
    content.add_top_bar(&adw::HeaderBar::new());
    content.set_content(Some(&splash));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Agent Terminal")
        .default_width(950)
        .default_height(650)
        .content(&content)
        .build();
    window.connect_close_request(|_| {
        if RUNNING.with(|r| r.borrow_mut().take()).is_some() {
            info!("store upgrade: window closed; the next start upgrades the store again");
        }
        glib::Propagation::Proceed
    });

    let hold = if config.skip_load_animation {
        Duration::ZERO
    } else {
        SHOWN_AT_LEAST
    };
    let started = Rc::new(Cell::new(false));
    let start = {
        let app = app.downgrade();
        move || {
            if !started.replace(true) {
                run(app.clone(), path.clone(), hold);
            }
        }
    };
    let frames = Cell::new(0u32);
    let drawn = start.clone();
    window.add_tick_callback(move |_, _| {
        frames.set(frames.get() + 1);
        if frames.get() < 3 {
            return glib::ControlFlow::Continue;
        }
        drawn();
        glib::ControlFlow::Break
    });
    glib::timeout_add_local_once(DRAW_WAIT, start);
    RUNNING.with(|r| {
        *r.borrow_mut() = Some(Running {
            window: window.clone(),
            status,
            then: vec![then],
        });
    });
    window.present();
}

/// Upgrades the store off the main thread, then runs what waited for it.
fn run(app: glib::WeakRef<adw::Application>, path: PathBuf, hold: Duration) {
    glib::spawn_future_local(async move {
        let started = Instant::now();
        let outcome = gtk4::gio::spawn_blocking(move || upgrade(&path))
            .await
            .unwrap_or_else(|_| Err(StoreError::Failed("the upgrade stopped part-way".into())));
        let ms = started.elapsed().as_millis();
        match outcome {
            Ok(()) => info!(ms, "store upgrade: done"),
            Err(e) => {
                error!(ms, "store upgrade: failed: {e}");
                imp::refuse_store(e);
            }
        }
        glib::timeout_future(hold.saturating_sub(started.elapsed())).await;
        let Some(running) = RUNNING.with(|r| r.borrow_mut().take()) else {
            return;
        };
        if let Some(app) = app.upgrade() {
            for then in running.then {
                then(&app);
            }
        }
        running.window.destroy();
    });
}

/// Upgrades the store at `path`, showing each step on the main thread.
fn upgrade(path: &Path) -> agent_kit::store::Result<()> {
    Store::upgrade(path, |step| {
        glib::MainContext::default()
            .invoke_with_priority(glib::Priority::DEFAULT, move || show(step));
    })
}

fn show(step: UpgradeStep) {
    RUNNING.with(|r| {
        if let Some(running) = r.borrow().as_ref() {
            running.status.set_text(&step.says());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::pump_until;

    fn status() -> String {
        RUNNING.with(|r| {
            r.borrow()
                .as_ref()
                .map(|r| r.status.text().to_string())
                .unwrap_or_default()
        })
    }

    fn is_current(path: &Path) -> bool {
        !needs_upgrade(path)
    }

    /// Checks the whole start: splash first, upgrade off the main thread, then what waited.
    #[test]
    #[ignore = "native GTK window; run alone in an isolated display"]
    fn native_the_splash_is_up_before_the_upgrade_and_says_each_step() {
        let ctx = crate::testutil::native_init();
        let app = imp::test_support::test_app("org.test.Upgrade", true);
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("agent-terminal").join("threads.db");
        agent_kit::store::create_old_store(&path, 13);
        let opened = Rc::new(RefCell::new(Vec::new()));
        let open = |name: &'static str| -> Then {
            let opened = opened.clone();
            Box::new(move |_| opened.borrow_mut().push(name))
        };

        let gate = std::fs::File::create(path.with_extension("db.upgrade-lock")).expect("lock");
        gate.lock().expect("hold the upgrade");
        when_ready_at(&app, Some(path.clone()), open("window"));
        assert!(!is_current(&path), "nothing is upgraded before the splash");
        let window = RUNNING.with(|r| r.borrow().as_ref().map(|r| r.window.clone()));
        let window = window.expect("the splash's window");
        assert!(pump_until(&ctx, 5, || window.is_mapped()));
        assert_eq!(status(), UpgradeStep::Waiting.says());
        let said = Rc::new(RefCell::new(Vec::new()));
        let heard = said.clone();
        RUNNING.with(|r| {
            let running = r.borrow();
            let label = &running.as_ref().expect("running").status;
            label.connect_label_notify(move |l| heard.borrow_mut().push(l.text().to_string()));
        });
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "store-upgrade");

        when_ready_at(&app, Some(path.clone()), open("resume"));
        assert!(present_running(), "a second launch finds the splash");
        assert!(opened.borrow().is_empty(), "both wait for the store");
        assert!(!is_current(&path));

        gate.unlock().expect("let the upgrade go on");
        assert!(pump_until(&ctx, 10, || opened.borrow().len() == 2));
        assert_eq!(*opened.borrow(), ["window", "resume"]);
        for step in [UpgradeStep::Migrating { version: 14 }, UpgradeStep::Saving] {
            assert!(said.borrow().contains(&step.says()), "{:?}", said.borrow());
        }
        assert!(is_current(&path));
        assert!(!present_running());
        assert!(pump_until(&ctx, 2, || !window.is_visible()));

        when_ready_at(&app, Some(path), open("current"));
        assert_eq!(opened.borrow().last(), Some(&"current"), "opened at once");
        assert!(!present_running(), "a current store shows no splash");
    }

    /// Checks that the upgrade's steps reach the splash while the main loop is never idle.
    #[test]
    #[ignore = "native GTK window; run alone in an isolated display"]
    fn native_the_steps_are_shown_while_the_main_loop_is_busy() {
        let ctx = crate::testutil::native_init();
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("agent-terminal").join("threads.db");
        agent_kit::store::create_old_store(&path, 13);
        let app = imp::test_support::test_app("org.test.UpgradeIdle", true);
        let window = adw::ApplicationWindow::new(&*app);
        let status = gtk4::Label::new(None);
        let said = Rc::new(RefCell::new(Vec::new()));
        let heard = said.clone();
        status.connect_label_notify(move |l| heard.borrow_mut().push(l.text().to_string()));
        RUNNING.with(|r| {
            *r.borrow_mut() = Some(Running {
                window: window.clone(),
                status,
                then: Vec::new(),
            });
        });

        let busy =
            glib::idle_add_local_full(glib::Priority::HIGH_IDLE, || glib::ControlFlow::Continue);
        std::thread::spawn(move || upgrade(&path))
            .join()
            .expect("the upgrading thread")
            .expect("upgrade");
        let last = UpgradeStep::Saving.says();
        assert!(
            pump_until(&ctx, 5, || said.borrow().contains(&last)),
            "{:?}",
            said.borrow()
        );
        assert!(said
            .borrow()
            .contains(&UpgradeStep::Migrating { version: 14 }.says()));
        busy.remove();
        RUNNING.with(|r| r.borrow_mut().take());
        window.destroy();
    }

    #[test]
    #[ignore = "native GTK window; run alone in an isolated display"]
    fn native_a_failed_upgrade_is_said_and_not_tried_again() {
        let ctx = crate::testutil::native_init();
        let app = imp::test_support::test_app("org.test.UpgradeFails", true);
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("agent-terminal").join("threads.db");
        agent_kit::store::create_old_store(&path, 13);
        std::fs::write(path.with_file_name("backups"), "in the way").expect("block the backup");
        let opened = Rc::new(Cell::new(false));
        let seen = opened.clone();
        when_ready_at(&app, Some(path.clone()), Box::new(move |_| seen.set(true)));
        assert!(pump_until(&ctx, 10, || opened.get()));
        assert!(!is_current(&path), "the store is as it was");
        std::fs::remove_file(path.with_file_name("backups")).expect("unblock");
        assert!(
            imp::opens_refused(&path),
            "the failure is kept for the open"
        );
        assert!(!is_current(&path), "the open did not upgrade it");
    }
}
