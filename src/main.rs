//! Agent Terminal
//!
//! A standalone GTK4 terminal purpose-built for driving an AI coding CLI
//! (Claude, Antigravity/`agy`, or Gemini) in a focused, tabbed window.

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib, CssProvider, STYLE_PROVIDER_PRIORITY_APPLICATION};
use std::io::IsTerminal;
use tracing::{debug, info, warn};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};

mod a11y;
mod accels;
mod accept_loop;
mod account_status;
mod agent_home;
mod agent_proc;
mod always_allow;
mod approval_hook;
mod approval_server;
mod attachments;
mod availability;
mod brand;
mod chat;
mod claude_probe;
mod codex_home;
mod codex_probe;
pub mod config;
mod cross_agent_mcp;
mod delegation;
mod dialogs;
mod diff_tool;
mod editor_tool;
mod environment_review;
mod freshness;
mod hook_config;
mod icons;
mod launch;
mod local_headroom;
mod model_catalog;
mod model_tags_file;
mod palette;
mod probe;
mod review_popover;
mod style;
mod support;
mod tag_edit;
mod tags_cli;
#[cfg(not(feature = "terminal"))]
pub mod terminal_stub;
#[cfg(test)]
mod testutil;
mod theme;
mod uninstall;
mod usage_file;
mod utils;
mod window;
// The GTK-free logic lives in `agent-kit`; these imports keep the
// `crate::git::…` style paths used throughout the app.
use agent_kit::{diff, git, handoff, restore, worktree};
use window::AgentTerminalWindow;

const APP_ID: &str = "ca.nuvek.AgentTerminal";

/// Application entry point.
fn main() -> glib::ExitCode {
    if std::env::args().nth(1).as_deref() == Some(agent_kit::mcp_guardian::GUARDIAN_FLAG) {
        return glib::ExitCode::from(agent_kit::mcp_guardian::main() as u8);
    }
    // A stdio MCP server has no GTK, display or GApplication lifecycle.
    if std::env::args().nth(1).as_deref() == Some(agent_core::delegation::BRIDGE_ARG) {
        return match cross_agent_mcp::run() {
            Ok(()) => glib::ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("{}", agent_core::redact::redact(&message));
                glib::ExitCode::FAILURE
            }
        };
    }
    // The Local agent's runner: a pipe-driven agent loop, before logging or any GTK setup.
    if std::env::args().nth(1).as_deref() == Some(agent_core::local_agent::RUNNER_FLAG) {
        let rest: Vec<String> = std::env::args().skip(2).collect();
        let code = agent_kit::local_agent::main(
            &rest,
            concat!("agent-terminal/", env!("CARGO_PKG_VERSION")),
        );
        return glib::ExitCode::from(code.clamp(0, 255) as u8);
    }
    // agy's PreToolUse gate: a short-lived blocking client, before logging or any GTK setup.
    if std::env::args().nth(1).as_deref() == Some("--approval-hook") {
        let _ = approval_hook::main();
        return glib::ExitCode::SUCCESS;
    }
    // A terminal conversation, not an instance: before logging, so the journal's lines do not
    // interleave with its questions.
    if std::env::args().nth(1).as_deref() == Some("--uninstall") {
        let rest: Vec<String> = std::env::args().skip(2).collect();
        return uninstall::cli(&rest);
    }
    // The user's model tags, read and edited from a terminal: no window, no logging setup.
    if std::env::args().nth(1).as_deref() == Some("tags") {
        let rest: Vec<String> = std::env::args().skip(2).collect();
        return glib::ExitCode::from(tags_cli::main(&rest).clamp(0, 255) as u8);
    }
    init_logging();

    // Hidden: a window holding only the chat view on a scripted backend (screenshots, review).
    if std::env::args().skip(1).any(|a| a == "--chat-demo") {
        return chat::view::demo::run();
    }
    // Hidden: the startup splash and skeleton of a launch that never finishes, on a loop.
    if std::env::args().skip(1).any(|a| a == "--loading-demo") {
        return window::loading_demo();
    }

    info!(
        "Starting Agent Terminal (v{})...",
        env!("CARGO_PKG_VERSION")
    );
    // HANDLES_COMMAND_LINE so `--resume` reaches the *running* instance: a second
    // launch forwards its arguments over D-Bus and exits, and the tab opens in
    // the window that is already there.
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    // `--help` names the build: the log line above reaches stderr only on a terminal.
    app.set_option_context_summary(Some(&format!(
        "Agent Terminal v{}",
        env!("CARGO_PKG_VERSION")
    )));
    app.add_main_option(
        "resume",
        glib::Char::from(b'r'),
        glib::OptionFlags::NONE,
        glib::OptionArg::String,
        "Open a tab resuming the session with this ID",
        Some("SESSION_ID"),
    );
    app.add_main_option(
        "dir",
        glib::Char::from(b'd'),
        glib::OptionFlags::NONE,
        glib::OptionArg::String,
        "Directory to resume in (default: where the session was recorded)",
        Some("DIR"),
    );
    // Listed for --help only: `main` handles it before the application starts.
    app.add_main_option(
        "uninstall",
        glib::Char::from(b'\0'),
        glib::OptionFlags::NONE,
        glib::OptionArg::None,
        "Remove Agent Terminal, asking whether to remove your configuration and data too \
         (must come first; --uninstall --help for its options)",
        None,
    );
    app.connect_handle_local_options(check_local_options);
    app.connect_command_line(handle_command_line);

    app.connect_startup(|app| {
        debug!("Application startup: loading CSS");
        icons::register();
        load_css();
        window::watch_config_file(app);
        window::start_scheduler(app);
        diff_tool::sweep_stale();
        agent_proc::sweep_stale_key_files();

        // Add "New Window" action
        let new_window_action = gtk4::gio::SimpleAction::new("new-window", None);
        new_window_action.connect_activate(glib::clone!(
            #[weak]
            app,
            move |_, _| {
                app.activate();
            }
        ));
        app.add_action(&new_window_action);

        // Targets of the out-of-quota notification. App-level, because a
        // notification is delivered to the application, not to a window: each
        // asks every window until the one holding the tab answers.
        let show_tab = gtk4::gio::SimpleAction::new("show-tab", Some(&u64::static_variant_type()));
        show_tab.connect_activate(glib::clone!(
            #[weak]
            app,
            move |_, target| {
                let Some(key) = target.and_then(|t| t.get::<u64>()) else {
                    return;
                };
                if !windows(&app).any(|w| w.show_tab(key)) {
                    info!("Notification named tab {key}, which has since closed");
                }
            }
        ));
        app.add_action(&show_tab);

        let continue_tab_in = gtk4::gio::SimpleAction::new(
            "continue-tab-in",
            Some(&<(u64, String)>::static_variant_type()),
        );
        continue_tab_in.connect_activate(glib::clone!(
            #[weak]
            app,
            move |_, target| {
                let Some((key, profile)) = target.and_then(|t| t.get::<(u64, String)>()) else {
                    return;
                };
                if !windows(&app).any(|w| w.continue_tab_in(key, &profile)) {
                    info!("Notification named tab {key}, which has since closed");
                }
            }
        ));
        app.add_action(&continue_tab_in);

        // Every shortcut is an application accelerator bound to a window action, so it is
        // caught before VTE sees the key press (see `accels`).
        accels::apply(app);
    });

    // The old side of any file opened in an external diff tool is deleted with the app, and no
    // agent outlives it.
    app.connect_shutdown(|_| {
        let started = std::time::Instant::now();
        diff_tool::remove_own();
        // The copies "Open in Image Viewer" handed to another app.
        attachments::remove_private_copies();
        let _ = delegation::shutdown_all();
        delegation::settle_shutdown(std::time::Duration::from_secs(3));
        delegation::final_cleanup();
        agent_proc::terminate_all();
        // A key file whose removal was queued may still be there: none outlives the app.
        agent_proc::remove_own_key_files();
        tracing::debug!(
            ms = started.elapsed().as_millis(),
            "shutdown: agents stopped"
        );
        // After the agents: their last events are queued by now. A window waits for the queue
        // before it goes (`closing`), so this normally finds it empty.
        window::close_store_writer(std::time::Duration::from_secs(5));
    });

    // A Settings uninstall quits as soon as its last window has gone: a background hold must not
    // keep the process (and the request) alive until some unrelated later quit.
    app.connect_window_removed(|app, _| {
        if uninstall::pending() && app.windows().is_empty() {
            info!("uninstall: last window closed, quitting");
            app.quit();
        }
    });

    app.connect_activate(|app| {
        if uninstall::pending() {
            info!("Activation refused: Agent Terminal is being uninstalled");
            return;
        }
        info!("Application activated: creating window");
        let window = AgentTerminalWindow::new(app);
        info!("Window created, presenting...");
        window.present();
        info!("Window presented");
    });

    info!("Running application loop...");
    let exit_code = app.run();
    info!("Application loop exited with code: {:?}", exit_code);
    // A Settings uninstall: every window has closed, the agents and the store with them.
    uninstall::after_quit();
    exit_code
}

/// The application's terminal windows.
fn windows(app: &adw::Application) -> impl Iterator<Item = AgentTerminalWindow> {
    app.windows()
        .into_iter()
        .filter_map(|w| w.downcast::<AgentTerminalWindow>().ok())
}

/// Validates the options in the *launching* process, before they are forwarded.
///
/// Doing it here means a bad ID or directory is reported on the terminal that
/// typed it. The primary instance's stderr may be nowhere, and printing to the
/// caller from there (`g_application_command_line_printerr`) would need GLib
/// 2.80. It's also the one place where a relative `--dir` still means the
/// caller's directory, so it's made absolute here.
fn check_local_options(
    _app: &adw::Application,
    options: &glib::VariantDict,
) -> std::ops::ControlFlow<glib::ExitCode> {
    use std::ops::ControlFlow::{Break, Continue};
    const USAGE_ERROR: u8 = 2;
    let usage_error = |message: String| {
        eprintln!("agent-terminal: {message}");
        Break(glib::ExitCode::from(USAGE_ERROR))
    };

    // Reaching here means it was not first, and `main` only takes it there.
    if options.contains("uninstall") {
        return usage_error("--uninstall must be the first argument".to_string());
    }

    let resume = options.lookup::<String>("resume").ok().flatten();
    let dir = options.lookup::<String>("dir").ok().flatten();

    let Some(resume) = resume else {
        return match dir {
            Some(_) => usage_error("--dir only applies with --resume".to_string()),
            None => Continue(()),
        };
    };

    match utils::validate_session_id(&resume) {
        Ok(id) => options.insert_value("resume", &id.to_variant()),
        Err(reason) => return usage_error(reason),
    }

    if let Some(dir) = dir {
        let path = std::path::PathBuf::from(utils::expand_tilde(&dir));
        let path = match std::env::current_dir() {
            Ok(cwd) if path.is_relative() => cwd.join(path),
            _ => path,
        };
        if !path.is_dir() {
            return usage_error(format!("--dir {} is not a directory", path.display()));
        }
        options.insert_value("dir", &path.to_string_lossy().to_variant());
    }
    Continue(())
}

/// Handles a launch's command line, in the primary instance.
///
/// With no options this is a plain activation, a new window as before. With
/// `--resume`, the tab opens in the active window, or in a new window when
/// there isn't one. The options were checked by [`check_local_options`], but
/// the ID is re-checked: anything on the session bus can send a command line.
fn handle_command_line(
    app: &adw::Application,
    cmdline: &gio::ApplicationCommandLine,
) -> glib::ExitCode {
    if uninstall::pending() {
        warn!("Launch refused: Agent Terminal is being uninstalled");
        return glib::ExitCode::FAILURE;
    }
    let options = cmdline.options_dict();
    let Some(resume) = options.lookup::<String>("resume").ok().flatten() else {
        app.activate();
        return glib::ExitCode::SUCCESS;
    };
    let session_id = match utils::validate_session_id(&resume) {
        Ok(id) => id.to_string(),
        Err(reason) => {
            warn!("Refusing a forwarded resume request: {reason}");
            return glib::ExitCode::FAILURE;
        }
    };
    // check_local_options made this absolute and checked it. A forwarded value
    // that isn't both came from somewhere else, so drop it and fall back to
    // the session-store lookup rather than guess what it was relative to.
    let dir = options
        .lookup::<String>("dir")
        .ok()
        .flatten()
        .filter(|dir| {
            let path = std::path::Path::new(dir);
            let usable = path.is_absolute() && path.is_dir();
            if !usable {
                warn!("Ignoring a forwarded --dir that is not an absolute directory: {dir}");
            }
            usable
        });

    info!("Command line asks to resume session {session_id}");
    let window = app
        .active_window()
        .and_downcast::<AgentTerminalWindow>()
        // A window that is closing takes no new thread.
        .filter(|w| !w.is_closing())
        .unwrap_or_else(|| AgentTerminalWindow::new(app));
    window.resume_session(session_id, dir);
    window.present();
    glib::ExitCode::SUCCESS
}

/// Initializes logging.
///
/// Prefers the systemd journal so a desktop-launched session is discoverable
/// with `journalctl --user -t agent-terminal -b`, and falls back to
/// stderr (used by `make start-local`) when the journal is unavailable. Level
/// defaults to `info` and is overridable via `RUST_LOG`. Also installs a panic
/// hook so a crash lands in the log instead of vanishing with the process.
fn init_logging() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Also log to the terminal when one is attached (e.g. `make start-local`).
    let stderr_layer = std::io::stderr()
        .is_terminal()
        .then(|| fmt::layer().with_writer(std::io::stderr));

    #[cfg(feature = "journald")]
    {
        // Send everything to the journal for desktop-launched sessions. Option<Layer>
        // is itself a no-op Layer, so a missing journal just drops this layer.
        let journald_layer = tracing_journald::layer()
            .map(|layer| layer.with_syslog_identifier("agent-terminal".to_string()))
            .map_err(|err| eprintln!("journald unavailable ({err}); relying on stderr"))
            .ok();

        tracing_subscriber::registry()
            .with(env_filter)
            .with(journald_layer)
            .with(stderr_layer)
            .init();
    }

    #[cfg(not(feature = "journald"))]
    {
        tracing_subscriber::registry()
            .with(env_filter)
            .with(stderr_layer)
            .init();
    }

    install_panic_hook();
}

/// Routes panics through `tracing` (so they reach the journal) before running
/// the default hook, which still prints the message and any backtrace.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        tracing::error!(panic.location = %location, "panic: {}", message);
        // The thread store's queued writes (the last of every open conversation) get a moment
        // to land before the process may go down.
        window::flush_store_for_panic(std::time::Duration::from_secs(1));
        default_hook(info);
    }));
}

/// Loads global application styles. Their colours are names (`@at_bg`, `@at_accent`…) that
/// `palette::apply` defines for the chosen theme; the window applies it before it draws.
fn load_css() {
    // Until a window applies the configured theme: the app's own, so a name never misses.
    palette::apply(config::ThemeChoice::default(), config::ThemePair::default());
    // The agents' colours (`@brand_claude`…), which no theme changes.
    brand::install();
    let provider = CssProvider::new();
    provider.load_from_data(&[GLOBAL_CSS, &palette::tag_chip_css(), &palette::kind_css()].concat());
    gtk4::style_context_add_provider_for_display(
        &gdk::Display::default().expect("Could not connect to a display."),
        &provider,
        STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// The app's global stylesheet, which [`load_css`] loads with the tag chips' colours.
pub(crate) const GLOBAL_CSS: &str = "
        window {
            background-color: @at_bg;
        }
        /* Every keyboard focus ring, libadwaita's included (it draws it half transparent):
           opaque, and at 3:1 on every surface (palette.rs: `every_palettes_controls_are_seen`). */
        :focus-visible {
            outline-color: @at_focus;
        }
        /* Custom sidebar and diff controls use an inset ring so list clipping cannot hide it.
           Settings uses standard Adwaita controls, with the same explicit ring. */
        .thread-list row:focus-visible,
        .thread-list button:focus-visible,
        .diff-files row:focus-visible,
        .diff-files button:focus-visible,
        .diff-files checkbutton:focus-visible,
        button.diff-commit:focus-visible,
        button.diff-merge:focus-visible,
        preferencespage button:focus-visible,
        preferencespage entry:focus-visible,
        preferencespage switch:focus-visible {
            outline: 2px solid @at_focus;
            outline-offset: -2px;
        }
        headerbar {
            background-color: @at_bg_deep;
            color: @at_fg;
            border-bottom: 1px solid @at_border;
        }
        label {
            color: @at_fg;
        }
        /* A coloured button sets its own text colour; the rule above, aimed at labels, would
           otherwise beat it (pale lavender on the lavender Allow button). */
        button.suggested-action label,
        button.destructive-action label {
            color: inherit;
        }
        .terminal-container {
            padding: 10px;
        }
        /* Font sizes are relative (to 11pt text: 24pt is 218%), so the app's text scale, set
           on every window (`style::set_text_scale`), reaches them. Libadwaita 1.5 (Ubuntu 24.04)
           also sets its typography classes in pt, which would block the window's percentage scale;
           relative sizes here let the scale reach every label on 1.5 too. */
        .title-1 {
            font-size: 218%;
            font-weight: bold;
            color: @at_accent;
        }
        .title-2, .title-3 {
            font-size: 136%;
        }
        .title-4 {
            font-size: 118%;
        }
        .caption, .caption-heading {
            font-size: 82%;
        }
        statuspage > scrolledwindow > viewport > box > clamp > box > .title {
            font-size: 181%;
        }
        statuspage.compact > scrolledwindow > viewport > box > clamp > box > .title,
        statuspage.spinner > scrolledwindow > viewport > box > clamp > box > .title {
            font-size: 136%;
        }
        .command-text {
            font-family: monospace;
            background-color: @at_bg_deep;
            padding: 12px;
            border-radius: 6px;
            color: @at_fg;
            border: 1px solid @at_border;
        }
        button.suggested-action {
            background-color: @at_accent;
            color: @at_bg;
            font-weight: bold;
            padding: 8px 20px;
            border-radius: 6px;
        }
        button.suggested-action:hover {
            background-color: @at_accent_hover;
        }
        /* Filled with the accent, which the focus colour may equal: the ring goes outside it,
           on the surface around it, where the focus colour reads at 3:1. */
        button.suggested-action:focus-visible {
            outline: 2px solid @at_focus;
            outline-offset: 2px;
        }
        .loading-text {
            font-size: 145%;
            font-weight: bold;
            color: @at_fg;
        }
        .loading-subtext {
            font-size: 100%;
            color: @at_fg_soft;
        }
        .exit-bar {
            background-color: @at_danger_bg;
            border-bottom: 1px solid @at_danger_border;
            padding: 8px 12px;
        }
        .exit-bar-text {
            color: @at_danger_text;
            font-weight: bold;
        }
        .warning-indicator {
            color: @at_danger;
        }
        .success-indicator {
            color: @at_success;
        }
        /* Deliberately distinct from both: an indicator whose source could not
           be read must never be mistaken for a healthy one. */
        .unknown-indicator {
            color: @at_fg_soft;
        }
        /* 3.0 thread sidebar */
        .thread-sidebar {
            background-color: mix(@at_bg_deep, @at_bg, 0.35);
            border-right: 1px solid @at_border;
        }
        .thread-list {
            background-color: transparent;
        }
        .thread-list row.folder-row {
            padding-top: 10px;
        }
        .folder-label {
            color: @at_fg_soft;
            margin-left: 6px;
        }
        /* A spin button's own buttons are touch targets too. */
        spinbutton > button {
            min-width: 24px;
            min-height: 24px;
        }
        .folder-toggle {
            padding: 2px 4px;
            min-height: 24px;
        }
        .folder-toggle .folder-label {
            margin-left: 0;
        }
        .folder-new-thread {
            padding: 2px;
            min-height: 24px;
            min-width: 24px;
        }
        .update-dot {
            color: @at_warning;
            font-size: 61%;
            margin: 3px 3px 0 0;
        }
        .thread-changes {
            color: @at_accent;
            font-weight: bold;
        }
        /* A count over a panel's toggle (Threads, Changes): what is waiting while it is hidden. */
        .panel-count-badge {
            background-color: @at_accent;
            color: @at_bg;
            border-radius: 999px;
            font-size: 61%;
            font-weight: bold;
            min-width: 1.4em;
            padding: 0 3px;
            margin: 1px 1px 0 0;
        }
        .panel-count-badge.attention {
            background-color: @at_warning;
        }
        .thread-list row.active-divider {
            padding: 8px 0 2px 0;
            min-height: 0;
        }
        .thread-list row.active-divider separator {
            min-height: 2px;
            background-color: @at_fg_soft;
            opacity: 0.35;
        }
        .dim-label {
            opacity: 1.0;
            color: @at_fg_dim;
        }
        .thread-row {
            padding: 2px 2px;
        }
        .thread-title {
            color: @at_fg;
        }
        .thread-title.open {
            color: @at_fg_strong;
            font-weight: bold;
        }
        /* The agents' own colours: not themed, they say which agent it is. */
        .thread-dot.dot-claude { color: @brand_claude; }
        .thread-dot.dot-agy { color: @brand_agy; }
        .thread-dot.dot-codex { color: @brand_codex; }
        .thread-dot.dot-local { color: @brand_local; }
        .thread-term { color: @at_fg_soft; }
        .thread-badge.badge-approval { color: @at_warning; }
        /* A thread waiting for approval while you are elsewhere glows until you look at it. */
        @keyframes attention-glow {
            from { background-color: alpha(@at_warning, 0.06); box-shadow: inset 3px 0 0 alpha(@at_warning, 0.5); }
            to { background-color: alpha(@at_warning, 0.22); box-shadow: inset 3px 0 0 @at_warning; }
        }
        row.needs-attention {
            animation: attention-glow 1.1s ease-in-out infinite alternate;
            border-radius: 6px;
        }
        row.needs-attention .thread-title { color: @at_warning_soft; }
        /* When the sidebar is collapsed, its toggle button pulses if another thread needs attention. */
        button.needs-attention {
            animation: attention-glow 1.1s ease-in-out infinite alternate;
            color: @at_warning;
        }
        button.has-unread {
            color: @at_accent;
        }
        /* Background work (sub-agents, background commands) the main agent is waiting on. */
        .thread-background { color: @at_info; }
        .thread-badge.badge-limited { color: @at_danger; }
        /* A thread whose work ended on an error: a filled pill, and the row tinted with a bar at
           its start, so it stands out until a turn completes or the error is dismissed. Still,
           never animated: it waits for you, it does not call. */
        .thread-badge.badge-failed {
            color: @at_bg;
            background-color: @at_danger;
            border-radius: 999px;
            padding: 0 6px;
            font-weight: bold;
        }
        row.thread-failed {
            background-color: alpha(@at_danger, 0.14);
            box-shadow: inset 3px 0 0 @at_danger;
            border-radius: 6px;
        }
        row.thread-failed .thread-title { color: @at_fg_strong; }
        .thread-badge.badge-unread { color: @at_accent; }
        /* The agent starting; a quiet colour, so it never reads as work running. */
        .thread-starting { color: @at_fg_soft; }
        /* The agent paused to save memory: a state, not an alert. */
        .thread-paused {
            color: @at_fg_soft;
            border: 1px solid alpha(@at_fg_soft, 0.4);
            border-radius: 6px;
            padding: 0 5px;
        }
        .thread-close, .thread-delete {
            min-width: 24px;
            min-height: 24px;
            padding: 0;
            opacity: 0.45;
        }
        /* Delete stays out of sight until you point at its row (or reach it with the keyboard). */
        .thread-delete { opacity: 0; }
        .thread-row:hover .thread-close,
        .thread-row:hover .thread-delete,
        .thread-close:focus-visible,
        .thread-delete:focus-visible {
            opacity: 0.85;
        }
        .thread-close:hover {
            opacity: 1.0;
        }
        .thread-delete:hover {
            opacity: 1.0;
            color: @at_danger;
        }
        .sidebar-footer {
            border-top: 1px solid @at_border;
        }
        .terminal-drawer {
            border-top: 1px solid @at_border;
        }
        .hook-entry {
            color: @at_fg;
        }
        headerbar .subtitle {
            font-size: 82%;
            color: @at_fg_soft;
        }
        /* The closing screen: the animation and one calm line below it. */
        .closing-screen {
            background-color: @at_bg;
        }
        .closing-step {
            color: @at_fg_soft;
            font-size: 100%;
        }
        button.closing-quit {
            font-size: 86%;
            color: @at_fg_dim;
            padding: 2px 10px;
            min-height: 0;
        }
        button.closing-quit:hover {
            color: @at_fg;
        }
        ";

#[cfg(test)]
mod brand_css_tests {
    use super::*;

    /// Needs a display and the brand CSS loaded process-wide, so it is not part of the window
    /// smoke test. Run it on a private display (an isolated Broadway or Xvfb session) with the test
    /// binary and `coloured_buttons_keep_their_text_colour --ignored --nocapture`.
    #[test]
    #[ignore = "loads the brand CSS on a display; run on a private display"]
    fn coloured_buttons_keep_their_text_colour() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        load_css();
        let window = gtk4::Window::new();
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let allow = gtk4::Button::with_label("Allow");
        allow.add_css_class("suggested-action");
        let plain = gtk4::Label::new(Some("text"));
        row.append(&allow);
        row.append(&plain);
        window.set_child(Some(&row));
        window.present();
        let ctx = glib::MainContext::default();
        while ctx.iteration(false) {}
        let label = allow
            .child()
            .and_then(|c| c.downcast::<gtk4::Label>().ok())
            .expect("a label");
        let rgb = |c: gdk::RGBA| [c.red(), c.green(), c.blue()].map(|v| (v * 255.0).round() as u8);
        eprintln!(
            "allow label {:?}, plain label {:?}",
            rgb(label.color()),
            rgb(plain.color())
        );
        assert_eq!(
            rgb(label.color()),
            [0x18, 0x14, 0x25],
            "dark text on the Allow button"
        );
        assert_eq!(
            rgb(plain.color()),
            [0xc8, 0xc8, 0xff],
            "other labels keep the brand colour"
        );
        window.destroy();
    }
}
