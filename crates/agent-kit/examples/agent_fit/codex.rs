use std::collections::{BTreeSet, HashMap};

use agent_core::adapter::{Action, Adapter, Command, Control, Mode, OpenSession};
use agent_core::attachment::{AttachmentKind, AttachmentRef, Origin, PromptAttachment};
use agent_core::catalog::parse_codex_models;
use agent_core::codex::{probe_reads, CodexAdapter};
use agent_core::delegation::authority::TaskMode;
use agent_core::delegation::sandbox::SandboxedCommands;
use agent_core::event::{Decision, Event};
use agent_core::quota::codex_signed_out;
use serde_json::{json, Value};

use crate::program::{Next, Program, Running};
use crate::protocol::{methods_in, Protocol};
use crate::report::{readable, Report, Trouble};

const ADAPTER_SOURCES: [&str; 3] = [
    include_str!("../../../agent-core/src/codex.rs"),
    include_str!("../../../agent-core/src/codex/elicitation.rs"),
    include_str!("../../../agent-core/src/codex/permissions.rs"),
];

const DECISIONS: [Decision; 5] = [
    Decision::Allow,
    Decision::AllowForSession,
    Decision::AllowAlways,
    Decision::Deny,
    Decision::Cancel,
];

const PROBE_IDS: u64 = 9_000;

/// Returns every protocol method the app's Codex adapter names.
pub fn adapter_methods() -> BTreeSet<String> {
    ADAPTER_SOURCES.iter().flat_map(|s| methods_in(s)).collect()
}

/// One way the app starts Codex.
#[derive(Clone)]
struct Start {
    name: String,
    open: OpenSession,
    worker: bool,
    sandbox: Option<SandboxedCommands>,
    shares_mcp: bool,
}

impl Start {
    /// Returns the adapter set up as the app sets it up for this start.
    fn adapter(&self) -> CodexAdapter {
        let mut adapter = CodexAdapter::new();
        if self.worker {
            adapter.supervise_as_child();
            adapter.set_project_instructions(Some("Be brief.".to_owned()));
            if let Some(sandbox) = self.sandbox {
                adapter.sandbox_child_commands(sandbox);
            }
            if self.shares_mcp {
                adapter.share_child_mcp(Some(self.open.cwd.clone()));
            }
        }
        adapter
    }
}

/// Returns every way the app starts Codex.
fn starts(program: &str, folder: &str) -> Vec<Start> {
    let open = |mode: Mode, bound: bool, resume: bool| OpenSession {
        program: program.to_owned(),
        extra_args: Vec::new(),
        cwd: folder.to_owned(),
        model: None,
        effort: None,
        mode,
        resume: resume.then(|| "th-saved".to_owned()),
        new_session_id: None,
        forced_permissive: false,
        delegation: bound.then(crate::idle_binding),
    };
    let mut starts = Vec::new();
    for mode in [Mode::Ask, Mode::AcceptEdits, Mode::Plan, Mode::Bypass] {
        for (bound, resume) in [(false, false), (true, false), (true, true)] {
            let how = match (bound, resume) {
                (false, _) => "",
                (true, false) => " that may start workers",
                (true, true) => ", resumed",
            };
            starts.push(Start {
                name: format!("a thread in {} mode{how}", mode.label()),
                open: open(mode, bound, resume),
                worker: false,
                sandbox: None,
                shares_mcp: false,
            });
        }
    }
    for mode in TaskMode::ALL {
        for network in [None, Some(false), Some(true)] {
            for shares_mcp in [false, true] {
                let how = match network {
                    None => "",
                    Some(false) => ", sandboxed",
                    Some(true) => ", sandboxed with network",
                };
                let shared = if shares_mcp { ", with MCP servers" } else { "" };
                starts.push(Start {
                    name: format!("a worker in {} mode{how}{shared}", mode.as_str()),
                    open: open(mode.as_mode(), true, false),
                    worker: true,
                    sandbox: network.map(|network| SandboxedCommands { network }),
                    shares_mcp,
                });
            }
        }
    }
    starts
}

/// Returns the JSON lines among an adapter's actions.
fn written(actions: Vec<Action>) -> Vec<Value> {
    actions
        .into_iter()
        .filter_map(|action| match action {
            Action::Write(lines) => Some(lines),
            _ => None,
        })
        .flatten()
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect()
}

/// Returns an image attachment that stands for a real one.
fn image() -> PromptAttachment {
    PromptAttachment {
        meta: AttachmentRef {
            id: "image".to_owned(),
            kind: AttachmentKind::Image,
            mime: "image/png".to_owned(),
            width: 1,
            height: 1,
            bytes: 1,
            name: None,
            origin: Origin::default(),
        },
        path: "/nonexistent/image.png".to_owned(),
        data_base64: String::new(),
    }
}

/// Plays a whole session to the adapter and returns every frame it writes.
fn played(start: &Start) -> Vec<Value> {
    let mut adapter = start.adapter();
    adapter.argv(&start.open);
    let mut frames: Vec<Value> = adapter
        .handshake()
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let mut answered = 0;
    while let Some(frame) = frames.get(answered) {
        let result = match frame.get("method").and_then(Value::as_str) {
            Some("initialize") => json!({}),
            Some("config/read") => json!({"config": {"mcp_servers": {}}, "layers": []}),
            Some("thread/start" | "thread/resume") => {
                json!({"thread": {"id": "th-1"}, "model": "m", "cwd": start.open.cwd})
            }
            _ => Value::Null,
        };
        if !result.is_null() {
            adapter.feed(&json!({"id": frame["id"], "result": result}).to_string());
            frames.extend(written(adapter.drain_outbox().actions));
        }
        answered += 1;
    }
    let mut say = |adapter: &mut CodexAdapter, command: Command| {
        frames.extend(written(adapter.encode(command).unwrap_or_default()));
        frames.extend(written(adapter.drain_outbox().actions));
    };
    say(
        &mut adapter,
        Command::SetModel {
            model: "m".to_owned(),
            effort: Some("high".to_owned()),
        },
    );
    say(
        &mut adapter,
        Command::Prompt {
            text: "hi".to_owned(),
            attachments: vec![image()],
        },
    );
    adapter.feed(
        &json!({"method": "turn/started", "params": {"threadId": "th-1", "turn": {"id": "tu-1"}}})
            .to_string(),
    );
    for command in [
        Command::steer("more"),
        Command::DelegatedSteer {
            text: "more".to_owned(),
            turn: "tu-1".to_owned(),
            tag: "tag".to_owned(),
        },
        Command::Interrupt,
        Command::Control {
            id: "models".to_owned(),
            control: Control::ListModels,
        },
        Command::prompt("/compact"),
    ] {
        say(&mut adapter, command);
    }
    frames
}

/// Returns the app's answer to an approval request of `method`.
fn approval_answer(method: &str, decision: Decision) -> Option<Value> {
    let start = starts("codex", "/work").into_iter().next()?;
    let mut adapter = start.adapter();
    adapter.argv(&start.open);
    adapter.handshake();
    adapter.feed(
        &json!({"id": 2, "result": {"thread": {"id": "th-1"}, "model": "m", "cwd": "/work"}})
            .to_string(),
    );
    adapter.feed(
        &json!({"method": "item/started", "params": {
            "threadId": "th-1", "turnId": "tu-1", "item": {
                "type": "fileChange", "id": "item-1", "status": "inProgress",
                "changes": [{"path": "a", "kind": {"type": "update"}, "diff": "@@ -1 +1 @@\n-a\n+b\n"}]
            }
        }})
        .to_string(),
    );
    let request = adapter
        .feed(
            &json!({"id": 17, "method": method, "params": {
                "threadId": "th-1", "turnId": "tu-1", "itemId": "item-1",
                "command": "ls", "cwd": "/work", "startedAtMs": 1
            }})
            .to_string(),
        )
        .into_iter()
        .find_map(|e| e.request)?;
    let actions = adapter
        .encode(Command::Approve {
            request,
            decision,
            updated_input: None,
            message: None,
        })
        .ok()?;
    written(actions).into_iter().next()?.get("result").cloned()
}

/// Has the program describe its protocol, with or without its experimental part.
fn protocol(program: &Program, experimental: bool) -> Result<Protocol, String> {
    let folder = program.file(if experimental {
        "protocol-experimental"
    } else {
        "protocol"
    });
    let out = folder.display().to_string();
    let mut args = vec!["app-server", "generate-json-schema", "--out", &out];
    if experimental {
        args.push("--experimental");
    }
    program
        .run(&args)
        .map_err(|why| format!("it no longer describes its protocol: {why}"))?;
    Protocol::read(&folder)
}

/// Compares everything the adapter can write with the protocol the program describes.
fn check_protocol(program: &Program, report: &mut Report) -> Result<(), Trouble> {
    let stable = protocol(program, false).map_err(Trouble::Mismatch)?;
    let experimental = protocol(program, true).map_err(Trouble::Mismatch)?;
    let before = report.raised;
    let used = adapter_methods();
    if used.is_empty() {
        return Err(Trouble::Unchecked(
            "no method was found in the adapter".to_owned(),
        ));
    }
    for method in stable.missing(&used) {
        report.mismatch(format!("the protocol has no {method} any more"));
    }
    if report.raised == before {
        report.pass(format!(
            "all {} methods the adapter names exist",
            used.len()
        ));
    }
    let before = report.raised;
    let mut count = 0;
    for start in starts(&program.name(), &program.folder()) {
        let described = if start.shares_mcp {
            &experimental
        } else {
            &stable
        };
        for frame in played(&start).iter().filter(|f| f.get("id").is_some()) {
            count += 1;
            let method = frame.get("method").and_then(Value::as_str).unwrap_or("?");
            for why in described
                .request_errors(frame)
                .map_err(Trouble::Unchecked)?
            {
                report.mismatch(format!("{method} is refused: {why}"));
            }
        }
    }
    for (id, (method, params)) in (PROBE_IDS..).zip(probe_reads()) {
        count += 1;
        let frame = json!({"id": id, "method": method, "params": params});
        for why in stable.request_errors(&frame).map_err(Trouble::Unchecked)? {
            report.mismatch(format!("{method} is refused: {why}"));
        }
    }
    if report.raised == before {
        report.pass(format!("{count} requests of the app fit the protocol"));
    }
    let before = report.raised;
    for method in [
        "item/commandExecution/requestApproval",
        "item/fileChange/requestApproval",
    ] {
        for decision in DECISIONS {
            let Some(answer) = approval_answer(method, decision) else {
                return Err(Trouble::Unchecked(format!(
                    "the adapter gave no answer to {method}"
                )));
            };
            for why in stable
                .answer_errors(method, &answer)
                .map_err(Trouble::Unchecked)?
            {
                report.mismatch(format!("the answer to {method} is refused: {why}"));
            }
        }
    }
    if report.raised == before {
        report.pass("the app's approval answers fit the protocol");
    }
    Ok(())
}

/// Describes a program that stopped talking.
fn stopped(name: &str, step: &str, next: &Next, running: Running) -> Trouble {
    let words = readable(&running.stop().join(" "));
    let how = match next {
        Next::Ended => "ended",
        _ => "went silent",
    };
    Trouble::Mismatch(format!("{name} {how} {step}: {words}"))
}

/// Opens a thread in the running program and reads its models and account, sending no message.
fn check_start(program: &Program, start: &Start, report: &mut Report) -> Result<(), Trouble> {
    let name = &start.name;
    let mut adapter = start.adapter();
    let args = adapter.argv(&start.open).split_off(1);
    let mut running = program.start(&args)?;
    let mut waiting: HashMap<u64, String> = HashMap::new();
    let send = |running: &mut Running, waiting: &mut HashMap<u64, String>, frame: &Value| {
        if let (Some(id), Some(method)) = (
            frame.get("id").and_then(Value::as_u64),
            frame.get("method").and_then(Value::as_str),
        ) {
            waiting.insert(id, method.to_owned());
        }
        running.send(&frame.to_string());
    };
    for line in adapter.handshake() {
        let frame = serde_json::from_str(&line).unwrap_or_default();
        send(&mut running, &mut waiting, &frame);
    }
    let mut started = false;
    let deadline = running.deadline();
    while !(started && waiting.is_empty()) {
        let frame = match running.next(deadline) {
            Next::Frame(frame) => frame,
            other => return Err(stopped(name, "before its thread started", &other, running)),
        };
        if frame.get("method").is_none() {
            let id = frame.get("id").and_then(Value::as_u64);
            let method = id.and_then(|id| waiting.remove(&id)).unwrap_or_default();
            if let Some(error) = frame.get("error") {
                return Err(Trouble::Mismatch(format!(
                    "{name}: {method} is refused: {}",
                    readable(&error.to_string())
                )));
            }
        }
        started |= adapter
            .feed(&frame.to_string())
            .iter()
            .any(|e| matches!(e.event, Event::SessionStarted { .. }));
        for frame in written(adapter.drain_outbox().actions) {
            send(&mut running, &mut waiting, &frame);
        }
    }
    for (id, (method, params)) in (PROBE_IDS..).zip(probe_reads()) {
        let frame = json!({"id": id, "method": method, "params": params});
        send(&mut running, &mut waiting, &frame);
    }
    let deadline = running.deadline();
    while !waiting.is_empty() {
        let frame = match running.next(deadline) {
            Next::Frame(frame) => frame,
            other => {
                return Err(stopped(
                    name,
                    "before it listed its models",
                    &other,
                    running,
                ))
            }
        };
        let id = frame.get("id").and_then(Value::as_u64);
        let Some(method) = id.and_then(|id| waiting.remove(&id)) else {
            continue;
        };
        let result = frame.get("result");
        match method.as_str() {
            "model/list" if result.is_none_or(|r| parse_codex_models(r).is_empty()) => {
                report.mismatch("model/list answers with no model the app can read");
            }
            "account/read" if !result.is_some_and(codex_signed_out) => {
                report.mismatch("account/read does not say that nobody is signed in");
            }
            _ => {}
        }
    }
    Ok(())
}

/// Compares Codex's protocol and its first messages with the adapter.
pub fn check(program: &Program, report: &mut Report) {
    report.outside.extend(
        [
            "Codex: what its notifications carry once a model answers",
            "Codex: an account's plan and its usage windows",
        ]
        .map(str::to_owned),
    );
    if let Err(trouble) = check_protocol(program, report) {
        report.trouble(trouble);
    }
    for start in starts(&program.name(), &program.folder()) {
        if start.open.resume.is_some() {
            continue;
        }
        let before = report.raised;
        if let Err(trouble) = check_start(program, &start, report) {
            report.trouble(trouble);
        }
        if report.raised == before {
            report.pass(start.name);
        }
    }
}
