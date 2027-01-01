use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;

use agent_core::adapter::{Action, Adapter, Command, Control, Mode, OpenSession};
use agent_core::catalog::{parse_claude_initialize, CatalogModel};
use agent_core::claude::{
    accepts_thinking_display, session_version, ClaudeAdapter, THINKING_DISPLAY_ARGS,
};
use agent_core::delegation::authority::TaskMode;
use agent_core::delegation::launch::{
    claude_child_args, claude_child_init_ok_with_grants, claude_parent_args, ChildMcpGrants,
};
use agent_core::delegation::sandbox::SandboxedCommands;
use agent_core::delegation::SERVER_NAME;
use agent_core::event::Event;
use agent_core::quota::claude_signed_out;
use serde_json::Value;

use crate::program::{Next, Program, Running};
use crate::report::{readable, Report, Trouble};

const SESSION: &str = "5f0c1c1e-7c1b-4a57-9d3e-0b1f6a2d9c10";

/// How the app starts a worker.
#[derive(Debug, Clone, Copy)]
struct Worker {
    mode: TaskMode,
    sandbox: Option<SandboxedCommands>,
}

/// One way the app starts Claude.
struct Start {
    name: String,
    open: OpenSession,
    worker: Option<Worker>,
}

/// Returns the value that follows `option` in `args`.
fn value_of<'a>(args: &'a [String], option: &str) -> Option<&'a str> {
    let at = args.iter().position(|a| a == option)?;
    args.get(at + 1).map(String::as_str)
}

/// Returns the strings of an array of names or of objects with a name.
fn names(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().or_else(|| v.get("name")?.as_str()))
        .map(str::to_owned)
        .collect()
}

/// Returns every way the app starts Claude, one per distinct command line.
fn starts(program: &Program, overlay: &str, model: &CatalogModel) -> Vec<Start> {
    let open = |mode: Mode, extra_args: Vec<String>| OpenSession {
        program: program.name(),
        extra_args,
        cwd: program.folder(),
        model: Some(model.id.clone()),
        effort: model.efforts.last().cloned(),
        mode,
        resume: None,
        new_session_id: None,
        forced_permissive: false,
        delegation: None,
    };
    let mut starts: Vec<Start> = [Mode::Ask, Mode::AcceptEdits, Mode::Plan, Mode::Bypass]
        .into_iter()
        .map(|mode| Start {
            name: format!("a thread in {} mode", mode.label()),
            open: open(mode, claude_parent_args(overlay)),
            worker: None,
        })
        .collect();
    if let Some(first) = starts.first_mut() {
        first.open.resume = Some(SESSION.to_owned());
        first.name = "a resumed thread".to_owned();
    }
    let mut seen: Vec<Vec<String>> = Vec::new();
    for mode in TaskMode::ALL {
        for network in [None, Some(false), Some(true)] {
            let sandbox = network.map(|network| SandboxedCommands { network });
            let args = claude_child_args(mode, overlay, sandbox);
            if seen.contains(&args) {
                continue;
            }
            seen.push(args.clone());
            let how = match network {
                None => "",
                Some(false) => ", sandboxed",
                Some(true) => ", sandboxed with network",
            };
            starts.push(Start {
                name: format!("a worker in {} mode{how}", mode.as_str()),
                open: open(mode.as_mode(), args),
                worker: Some(Worker { mode, sandbox }),
            });
        }
    }
    starts
}

/// Returns every question the app asks a running Claude.
pub fn controls() -> Vec<Control> {
    let server = || SERVER_NAME.to_owned();
    vec![
        Control::McpStatus,
        Control::McpToggle {
            server: server(),
            enabled: true,
        },
        Control::McpReconnect { server: server() },
        Control::GetSettings,
        Control::ListModels,
        Control::FileSuggestions {
            query: String::new(),
        },
        Control::ContextUsage,
        Control::Usage,
        Control::TaskOutput {
            task_id: "none".to_owned(),
        },
    ]
}

/// Explains a start that ended early from what the program wrote.
fn ended(name: &str, step: &str, running: Running) -> Trouble {
    let words = readable(&running.stop().join(" "));
    let lower = words.to_ascii_lowercase();
    if lower.contains("sandbox") && lower.contains("unavailable") {
        return Trouble::Unchecked(format!("{name}: this machine has no sandbox: {words}"));
    }
    Trouble::Mismatch(format!("{name} ended {step}: {words}"))
}

/// Waits for the frame `wanted` picks, feeding the adapter all frames up to it.
fn wait_for(
    running: &mut Running,
    adapter: &mut ClaudeAdapter,
    events: &mut Vec<Event>,
    wanted: impl Fn(&Value) -> bool,
) -> Next {
    let deadline = running.deadline();
    loop {
        match running.next(deadline) {
            Next::Frame(frame) => {
                let fed = adapter.feed(&frame.to_string());
                events.extend(fed.into_iter().map(|e| e.event));
                if wanted(&frame) {
                    return Next::Frame(frame);
                }
            }
            other => return other,
        }
    }
}

/// Returns whether `frame` answers the request `id`.
fn answers(frame: &Value, id: &str) -> bool {
    frame
        .pointer("/response/request_id")
        .and_then(Value::as_str)
        == Some(id)
}

/// Returns the text of a refused control request.
fn refusal(frame: &Value) -> Option<String> {
    let response = frame.get("response")?;
    (response.get("subtype").and_then(Value::as_str) == Some("error"))
        .then(|| readable(&response.get("error").unwrap_or(&Value::Null).to_string()))
}

/// Sends one control line and reports a request the program no longer knows.
fn ask(
    running: &mut Running,
    adapter: &mut ClaudeAdapter,
    line: &str,
    report: &mut Report,
) -> bool {
    let sent: Value = serde_json::from_str(line).unwrap_or_default();
    let text = |path: &str| sent.pointer(path).and_then(Value::as_str).unwrap_or("?");
    let (id, subtype) = (text("/request_id"), text("/request/subtype"));
    running.send(line);
    match wait_for(running, adapter, &mut Vec::new(), |f| answers(f, id)) {
        Next::Frame(frame) => {
            let unknown = frame
                .pointer("/response/error_code")
                .and_then(Value::as_str)
                == Some("unsupported_request");
            match refusal(&frame) {
                Some(why) if unknown || why.to_ascii_lowercase().contains("unsupported") => {
                    report.mismatch(format!("the request {subtype} is gone: {why}"));
                }
                _ if subtype == "list_models" && parse_claude_initialize(&frame).is_empty() => {
                    report.mismatch("list_models answers with no model the app can read");
                }
                _ => {}
            }
            true
        }
        _ => {
            report.mismatch(format!("the request {subtype} gets no answer"));
            false
        }
    }
}

/// Encodes a command into the lines the app would write.
fn lines(adapter: &mut ClaudeAdapter, command: Command) -> Vec<String> {
    adapter
        .encode(command)
        .into_iter()
        .flatten()
        .filter_map(|action| match action {
            Action::Write(lines) => Some(lines),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Asks a running program every control request the app has.
fn ask_everything(running: &mut Running, adapter: &mut ClaudeAdapter, report: &mut Report) {
    let mut commands: Vec<Command> = controls()
        .into_iter()
        .enumerate()
        .map(|(n, control)| Command::Control {
            id: format!("fit-{n}"),
            control,
        })
        .collect();
    commands.extend([
        Command::SetMode {
            mode: Mode::AcceptEdits,
        },
        Command::SetMode { mode: Mode::Ask },
        Command::SetModel {
            model: "default".to_owned(),
            effort: None,
        },
        Command::Interrupt,
    ]);
    let before = report.raised;
    let mut asked = 0;
    for command in commands {
        for line in lines(adapter, command) {
            if !ask(running, adapter, &line, report) {
                return;
            }
            asked += 1;
        }
    }
    if report.raised == before {
        report.pass(format!("{asked} control requests are known"));
    }
}

/// Compares what a started worker holds with what its command line asked for.
fn check_tools(name: &str, worker: Worker, args: &[String], init: &Value, report: &mut Report) {
    let got = names(init.get("tools"));
    let servers = names(init.get("mcp_servers"));
    let asked: BTreeSet<&str> = value_of(args, "--tools")
        .unwrap_or_default()
        .split(',')
        .collect();
    let has: BTreeSet<&str> = got.iter().map(String::as_str).collect();
    let dropped: Vec<&str> = asked.difference(&has).copied().collect();
    let added: Vec<&str> = has
        .difference(&asked)
        .copied()
        .filter(|t| !t.starts_with("mcp__"))
        .collect();
    if !dropped.is_empty() {
        report.mismatch(format!(
            "--tools silently drops {} ({name})",
            dropped.join(", ")
        ));
    }
    if !added.is_empty() {
        report.mismatch(format!(
            "--tools lets in {} unasked ({name})",
            readable(&added.join(", "))
        ));
    }
    let accepted = claude_child_init_ok_with_grants(
        worker.mode,
        worker.sandbox.is_some(),
        &got,
        &servers,
        &ChildMcpGrants::default(),
    );
    if !accepted && dropped.is_empty() && added.is_empty() {
        report.mismatch(format!(
            "the app would refuse {name}: tools {}, servers {}",
            readable(&got.join(", ")),
            readable(&servers.join(", "))
        ));
    }
}

/// Runs one start up to its first session frame and returns the models it offered.
fn check_start(
    program: &Program,
    version: &str,
    start: &Start,
    everything: bool,
    report: &mut Report,
) -> Result<Vec<CatalogModel>, Trouble> {
    let name = &start.name;
    let mut adapter = ClaudeAdapter::new();
    if start.worker.is_some() {
        adapter.supervise_as_child();
    }
    let mut args = adapter.argv(&start.open).split_off(1);
    if accepts_thinking_display(version) {
        args.extend(THINKING_DISPLAY_ARGS.map(str::to_owned));
    }
    let mut running = program.start(&args)?;
    adapter.bind_launch(&start.open);
    for line in adapter.handshake() {
        running.send(&line);
    }
    let mut events = Vec::new();
    let hello = match wait_for(&mut running, &mut adapter, &mut events, |f| {
        f.get("type").and_then(Value::as_str) == Some("control_response")
    }) {
        Next::Frame(frame) => frame,
        Next::Ended => return Err(ended(name, "before it answered initialize", running)),
        Next::Silent => {
            return Err(Trouble::Mismatch(format!(
                "{name} never answered initialize"
            )))
        }
    };
    if let Some(why) = refusal(&hello) {
        return Err(Trouble::Mismatch(format!(
            "{name}: initialize is refused: {why}"
        )));
    }
    if !adapter.handshake_answered() {
        return Err(Trouble::Mismatch(format!(
            "{name}: the app does not recognise the answer to initialize"
        )));
    }
    let models = parse_claude_initialize(&hello);
    if models.is_empty() {
        report.mismatch("initialize lists no model the app can read");
    }
    if !claude_signed_out(&hello) {
        return Err(Trouble::Mismatch(format!(
            "{name}: initialize does not say that nobody is signed in, so no message was sent"
        )));
    }
    if everything {
        ask_everything(&mut running, &mut adapter, report);
    }
    for line in lines(&mut adapter, Command::prompt("hi")) {
        running.send(&line);
    }
    let init = match wait_for(&mut running, &mut adapter, &mut events, |f| {
        f.get("type").and_then(Value::as_str) == Some("system")
            && f.get("subtype").and_then(Value::as_str) == Some("init")
    }) {
        Next::Frame(frame) => frame,
        Next::Ended => return Err(ended(name, "before it described its session", running)),
        Next::Silent => {
            return Err(Trouble::Mismatch(format!(
                "{name} never described its session"
            )))
        }
    };
    if !events
        .iter()
        .any(|e| matches!(e, Event::SessionStarted { .. }))
    {
        report.mismatch(format!("{name}: the app reads no session from system/init"));
    }
    if session_version(&init) != Some(version) {
        report.mismatch("system/init does not report the program's version");
    }
    let mode = init.get("permissionMode").and_then(Value::as_str);
    if mode != value_of(&args, "--permission-mode") {
        report.mismatch(format!(
            "{name} started in permission mode {}",
            readable(mode.unwrap_or("none"))
        ));
    }
    if value_of(&args, "--mcp-config").is_some()
        && !names(init.get("mcp_servers")).contains(&SERVER_NAME.to_owned())
    {
        report.mismatch(format!("{name}: --mcp-config adds no server"));
    }
    if let Some(worker) = start.worker {
        check_tools(name, worker, &args, &init, report);
    }
    let warned: Vec<String> = running
        .stop()
        .into_iter()
        .filter(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("unknown") || l.contains("ignoring")
        })
        .collect();
    if !warned.is_empty() {
        report.mismatch(format!(
            "{name} ignores something: {}",
            readable(&warned.join(" "))
        ));
    }
    Ok(models)
}

/// Returns whether this process runs as root.
fn is_root() -> bool {
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

/// Starts Claude in every way the app does and compares each with the adapter.
pub fn check(program: &Program, version: &str, report: &mut Report) {
    report.outside.extend(
        [
            "Claude: everything after a model answers (messages, thinking, tool use, approvals)",
            "Claude: an account's plan and its usage windows",
        ]
        .map(str::to_owned),
    );
    let overlay = program.file("overlay.json");
    let servers = crate::idle_binding().claude_overlay(std::process::id());
    if let Err(e) = std::fs::write(&overlay, servers.to_string()) {
        report.trouble(Trouble::Unchecked(format!("no overlay file: {e}")));
        return;
    }
    let overlay = overlay.display().to_string();
    let first = Start {
        name: "a new thread".to_owned(),
        open: OpenSession {
            program: program.name(),
            extra_args: claude_parent_args(&overlay),
            cwd: program.folder(),
            model: None,
            effort: None,
            mode: Mode::Ask,
            resume: None,
            new_session_id: Some(SESSION.to_owned()),
            forced_permissive: false,
            delegation: None,
        },
        worker: None,
    };
    let before = report.raised;
    let models = match check_start(program, version, &first, true, report) {
        Ok(models) => models,
        Err(trouble) => {
            report.trouble(trouble);
            return;
        }
    };
    if report.raised == before {
        report.pass(first.name);
    }
    let Some(model) = models.iter().find(|m| !m.efforts.is_empty()) else {
        report.mismatch("no model lists the efforts it takes");
        return;
    };
    for start in starts(program, &overlay, model) {
        if start.open.mode == Mode::Bypass && is_root() {
            report
                .outside
                .push(format!("Claude: {}, which root may not use", start.name));
            continue;
        }
        let before = report.raised;
        if let Err(trouble) = check_start(program, version, &start, false, report) {
            report.trouble(trouble);
        }
        if report.raised == before {
            report.pass(start.name);
        }
    }
}
