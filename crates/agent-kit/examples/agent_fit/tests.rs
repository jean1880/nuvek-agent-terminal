use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_core::adapter::Control;
use serde_json::{json, Value};

use super::*;
use crate::codex::adapter_methods;
use crate::protocol::methods_in;
use crate::report::Report;

const VERSION: &str = "9.9.9";

const CLAUDE: &str = r#"#!/bin/sh
[ "$1" = --version ] && echo '9.9.9 (Claude Code)' && exit 0
tools=Bash mode=default prev=
for a in "$@"; do
  [ "$a" = '<gone option>' ] && echo "error: unknown option '$a'" >&2 && exit 1
  case "$prev" in --tools) tools=$a ;; --permission-mode) mode=$a ;; esac
  prev=$a
done
list=$(printf '%s\n' "$tools" | tr ',' '\n' | grep -vx '<dropped tool>' | sed 's/.*/"&"/' | paste -sd, -)
say() { echo '{"type":"control_response","response":{"subtype":"success","request_id":"'"$id"'","response":'"$1"'}}'; }
refuse() { echo '{"type":"control_response","response":{"subtype":"error","request_id":"'"$id"'","error":"'"$1"'"}}'; }
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  asked=$(printf '%s' "$line" | sed -n 's/.*"mode":"\([^"]*\)".*/\1/p')
  case "$line" in
  *'"<gone request>"'*)
    echo '{"type":"control_response","response":{"subtype":"error","request_id":"'"$id"'","error":"Unsupported control request subtype","error_code":"unsupported_request"}}' ;;
  *'"initialize"'*) say '{"account":{"tokenSource":"<token source>"},"models":[{"value":"m","displayName":"M","supportedEffortLevels":["low","high"]}]}' ;;
  *'"mcp_status"'*) say '{"mcpServers":[{"name":"agent_terminal","status":"failed"}]}' ;;
  *'"mcp_toggle"'*) refuse 'Connection closed' ;;
  *'"mcp_reconnect"'*) refuse 'Connection closed' ;;
  *'"get_settings"'*) say '{"effective":{}}' ;;
  *'"list_models"'*) say '{"models":[{"value":"m"}]}' ;;
  *'"file_suggestions"'*) say '{"suggestions":[]}' ;;
  *'"get_context_usage"'*) say '{"totalTokens":1,"maxTokens":2,"categories":[]}' ;;
  *'"get_usage"'*) say '{"rate_limits":null}' ;;
  *'"get_task_output"'*) refuse 'get_task_output: no shell or Monitor task with that task_id in this session' ;;
  *'"set_permission_mode"'*) say '{"mode":"'"$asked"'"}' ;;
  *'"set_model"'*) say '{"model":"m"}' ;;
  *'"interrupt"'*) say '{"still_queued":[]}' ;;
  *)
    echo '{"type":"system","subtype":"init","session_id":"s","cwd":"/","model":"m","tools":['"$list"'],"mcp_servers":[{"name":"agent_terminal","status":"failed"}],"permissionMode":"'"$mode"'","claude_code_version":"9.9.9"}' ;;
  esac
done
"#;

const CODEX: &str = r#"#!/bin/sh
[ "$1" = --version ] && echo 'codex-cli 9.9.9' && exit 0
here=$(dirname "$0")
for a in "$@"; do
  [ "$a" = '<gone option>' ] && echo "Error: Unknown feature flag: $a" >&2 && exit 1
done
if [ "$2" = generate-json-schema ]; then
  cp "$here"/schema/*.json "$4"/ 2>/dev/null || { mkdir -p "$4" && cp "$here"/schema/*.json "$4"/; }
  exit 0
fi
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
  *'"initialized"'*) ;;
  *'"config/read"'*) echo '{"id":'"$id"',"result":{"config":{"mcp_servers":{}},"layers":[]}}' ;;
  *'"thread/start"'*) echo '{"id":'"$id"',"result":{"thread":{"id":"t"},"model":"m","cwd":"/"}}' ;;
  *'"model/list"'*) echo '{"id":'"$id"',"result":{"data":[{"id":"m","model":"m","displayName":"M","supportedReasoningEfforts":[{"reasoningEffort":"low"}],"defaultReasoningEffort":"low","hidden":false,"isDefault":true}]}}' ;;
  *'"account/read"'*) echo '{"id":'"$id"',"result":{"account":null,"requiresOpenaiAuth":true}}' ;;
  *'"account/rateLimits/read"'*) echo '{"id":'"$id"',"error":{"code":-32600,"message":"codex account authentication required to read rate limits"}}' ;;
  *) echo '{"id":'"$id"',"result":{"userAgent":"codex"}}' ;;
  esac
done
"#;

/// Writes an executable stand-in and returns its path.
fn stand_in(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("stand-in");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&path)
        .expect("stand-in");
    std::io::Write::write_all(&mut file, body.as_bytes()).expect("body");
    path
}

/// Checks a stand-in with each `(from, to)` change made to its script.
fn run(agent: Agent, body: &str, changes: &[(&str, &str)], setup: impl Fn(&Path)) -> Report {
    let dir = tempfile::tempdir().expect("dir");
    setup(dir.path());
    let mut body = body.to_owned();
    for (from, to) in changes {
        assert!(body.contains(from), "{from}");
        body = body.replace(from, to);
    }
    let path = stand_in(dir.path(), &body);
    let program =
        Program::new(&path, &dir.path().join("home"), Duration::from_secs(20)).expect("home");
    check(agent, &program, VERSION, false)
}

fn claude(changes: &[(&str, &str)]) -> Report {
    let mut all = changes.to_vec();
    if !all.iter().any(|(from, _)| *from == "<token source>") {
        all.push(("<token source>", "none"));
    }
    run(Agent::Claude, CLAUDE, &all, |_| {})
}

/// Writes a protocol that has the methods `keep` picks and lets `params` change each request.
fn write_schema(dir: &Path, keep: impl Fn(&str) -> bool, params: &Value) {
    let folder = dir.join("schema");
    std::fs::create_dir_all(&folder).expect("schema");
    let mut methods = adapter_methods();
    methods.insert("initialize".to_owned());
    let messages: Vec<Value> = methods
        .iter()
        .filter(|m| keep(m))
        .map(|m| {
            json!({"type": "object", "required": ["id", "method"], "properties": {
                "id": {}, "method": {"enum": [m]},
                "params": params.get(m).cloned().unwrap_or(json!({})),
            }})
        })
        .collect();
    let schema = json!({"oneOf": messages}).to_string();
    for name in [
        "ClientRequest",
        "ClientNotification",
        "ServerRequest",
        "ServerNotification",
    ] {
        std::fs::write(folder.join(format!("{name}.json")), &schema).expect("schema");
    }
    for name in ["CommandExecution", "FileChange"] {
        let path = folder.join(format!("{name}RequestApprovalResponse.json"));
        std::fs::write(path, "{}").expect("schema");
    }
}

fn mismatches(report: &Report) -> Vec<&str> {
    report
        .troubles
        .iter()
        .filter_map(|t| match t {
            Trouble::Mismatch(what) => Some(what.as_str()),
            Trouble::Unchecked(_) => None,
        })
        .collect()
}

#[test]
fn a_claude_that_answers_as_the_app_expects_fits() {
    let report = claude(&[]);
    assert_eq!(report.troubles, []);
    assert_eq!(report.verdict(), Verdict::Fits);
    let lines = report.lines("Claude Code 9.9.9");
    assert!(lines.contains(&"pass: --version reports 9.9.9".to_owned()));
    assert!(lines.iter().any(|l| l.starts_with("out of reach: ")));
}

#[test]
fn a_tool_that_the_tools_option_silently_drops_is_named_with_the_version() {
    for tool in ["Grep", "WebSearch"] {
        let report = claude(&[("<dropped tool>", tool)]);
        assert_eq!(report.verdict(), Verdict::Mismatch);
        let lines = report.lines("Claude Code 9.9.9");
        let wanted = format!("MISMATCH in Claude Code 9.9.9: --tools silently drops {tool} (");
        assert!(lines.iter().any(|l| l.starts_with(&wanted)), "{lines:?}");
    }
}

#[test]
fn a_tool_nobody_asked_for_is_named() {
    let report = claude(&[("list=$(", "list='\"Cron\",'$(")]);
    assert!(mismatches(&report)
        .iter()
        .any(|m| m.contains("lets in Cron unasked")));
}

#[test]
fn a_removed_claude_option_and_request_are_named() {
    let report = claude(&[("<gone option>", "--restricted")]);
    assert!(mismatches(&report)
        .iter()
        .any(|m| m.contains("unknown option '--restricted'")));
    let report = claude(&[("<gone request>", "get_usage")]);
    assert!(mismatches(&report)
        .iter()
        .any(|m| m.contains("the request get_usage is gone or changed")));
}

#[test]
fn no_message_is_sent_to_a_claude_that_may_be_signed_in() {
    let report = claude(&[
        ("<token source>", "oauth"),
        ("  *)\n", "  *)\n touch sent\n"),
    ]);
    assert_eq!(report.verdict(), Verdict::Mismatch);
    assert!(mismatches(&report)[0].contains("no message was sent"));
}

#[test]
fn another_version_or_a_program_that_does_not_run_is_not_a_pass() {
    let report = claude(&[("echo '9.9.9", "echo '9.9.8")]);
    assert_eq!(report.verdict(), Verdict::Unchecked);
    let report = claude(&[("echo '9.9.9 (Claude Code)'", "exit 3")]);
    assert_eq!(report.verdict(), Verdict::Unchecked);
    assert_eq!(Report::default().verdict(), Verdict::Unchecked);
    let codes = [Verdict::Fits, Verdict::Mismatch, Verdict::Unchecked].map(Verdict::exit_code);
    assert_eq!(codes, [0, 1, 2]);
}

#[test]
fn a_machine_without_a_sandbox_is_not_a_mismatch() {
    let missing = "sandbox required but unavailable: dependencies are missing";
    let report = claude(&[(
        "  prev=$a",
        &format!("  [ \"$prev\" = --settings ] && echo '{missing}' >&2 && exit 1\n  prev=$a"),
    )]);
    assert_eq!(mismatches(&report), Vec::<&str>::new());
    assert_eq!(report.verdict(), Verdict::Unchecked);
}

#[test]
fn a_codex_that_answers_as_the_app_expects_fits() {
    let report = run(Agent::Codex, CODEX, &[], |dir| {
        write_schema(dir, |_| true, &json!({}))
    });
    assert_eq!(report.troubles, []);
    assert_eq!(report.verdict(), Verdict::Fits);
}

#[test]
fn a_codex_method_field_or_feature_that_went_away_is_named() {
    let report = run(Agent::Codex, CODEX, &[], |dir| {
        write_schema(dir, |m| m != "item/plan/delta", &json!({}))
    });
    assert_eq!(
        mismatches(&report),
        ["the protocol has no item/plan/delta any more"]
    );

    let steer = json!({"turn/steer": {"type": "object", "properties": {
        "threadId": {}, "input": {}
    }}});
    let report = run(Agent::Codex, CODEX, &[], |dir| {
        write_schema(dir, |_| true, &steer)
    });
    let found = mismatches(&report);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("turn/steer") && found[0].contains("expectedTurnId"),
        "{found:?}"
    );

    let report = run(
        Agent::Codex,
        CODEX,
        &[("<gone option>", "multi_agent")],
        |dir| write_schema(dir, |_| true, &json!({})),
    );
    assert!(mismatches(&report)
        .iter()
        .any(|m| m.contains("Unknown feature flag: multi_agent")));
}

#[test]
fn methods_are_read_from_the_adapters_shipped_code() {
    let source = "match m { \"turn/started\" => \"a b\", \"x/1\" => 1 }\n#[cfg(test)]\nmod tests { \"no/test\" }";
    assert_eq!(
        methods_in(source).into_iter().collect::<Vec<_>>(),
        ["turn/started"]
    );
    let used = adapter_methods();
    for method in [
        "initialize",
        "thread/start",
        "turn/start",
        "item/fileChange/requestApproval",
        "account/rateLimits/read",
        "mcpServer/elicitation/request",
    ] {
        assert!(used.contains(method) || method == "initialize", "{method}");
    }
}

#[test]
fn every_control_of_the_app_is_asked() {
    let position = |control: &Control| match control {
        Control::McpStatus => 0,
        Control::McpToggle { .. } => 1,
        Control::McpReconnect { .. } => 2,
        Control::GetSettings => 3,
        Control::ListModels => 4,
        Control::FileSuggestions { .. } => 5,
        Control::ContextUsage => 6,
        Control::Usage => 7,
        Control::TaskOutput { .. } => 8,
    };
    let asked: Vec<i32> = claude::controls().iter().map(position).collect();
    assert_eq!(asked, (0..9).collect::<Vec<_>>());
}

/// Returns the reasons a report gives for what it could not check.
fn unchecked(report: &Report) -> Vec<&str> {
    report
        .troubles
        .iter()
        .filter_map(|t| match t {
            Trouble::Unchecked(what) => Some(what.as_str()),
            Trouble::Mismatch(_) => None,
        })
        .collect()
}

#[test]
fn an_empty_or_changed_answer_to_a_claude_request_is_a_mismatch() {
    for (request, answer) in [
        (
            "mcp_status",
            r#"{"mcpServers":[{"name":"agent_terminal","status":"failed"}]}"#,
        ),
        ("get_settings", r#"{"effective":{}}"#),
        ("list_models", r#"{"models":[{"value":"m"}]}"#),
        ("file_suggestions", r#"{"suggestions":[]}"#),
        (
            "get_context_usage",
            r#"{"totalTokens":1,"maxTokens":2,"categories":[]}"#,
        ),
        ("get_usage", r#"{"rate_limits":null}"#),
        ("set_permission_mode", r#"{"mode":"'"$asked"'"}"#),
        ("set_model", r#"{"model":"m"}"#),
        ("interrupt", r#"{"still_queued":[]}"#),
    ] {
        for other in ["{}", "null", r#"{"renamed":[]}"#] {
            let report = claude(&[(&format!("say '{answer}'"), &format!("say '{other}'"))]);
            let wanted = format!("{request} answers in a shape the app does not read: {other}");
            assert!(mismatches(&report).contains(&wanted.as_str()), "{report:?}");
            assert_eq!(report.verdict(), Verdict::Mismatch);
        }
    }
}

#[test]
fn a_claude_refusal_passes_only_when_it_is_listed() {
    let task = "get_task_output: no shell or Monitor task with that task_id in this session";
    for (request, refusal) in [
        ("mcp_toggle", "Connection closed"),
        ("get_task_output", task),
    ] {
        let arm = format!("*'\"{request}\"'*) refuse '{refusal}'");
        let changed = |answer: &str| claude(&[(&arm, &format!("*'\"{request}\"'*) {answer}"))]);
        let report = changed("refuse 'Something else went wrong'");
        assert_eq!(mismatches(&report), Vec::<&str>::new());
        assert!(unchecked(&report)[0].starts_with(&format!("{request} is refused for a reason")));
        assert_eq!(report.verdict(), Verdict::Unchecked);

        let report = changed("refuse 'No such control: not found'");
        assert!(mismatches(&report)[0].contains(&format!("{request} is gone or changed")));

        let report = changed("say '{}'");
        assert!(unchecked(&report)[0].starts_with(&format!("{request} succeeds where")));
        assert_eq!(report.verdict(), Verdict::Unchecked);
    }
    let report = claude(&[("say '{\"still_queued\":[]}'", "refuse 'No turn is running'")]);
    assert_eq!(report.verdict(), Verdict::Unchecked);
}

#[test]
fn a_codex_answer_that_is_not_the_signed_out_refusal_is_not_a_pass() {
    let refusal =
        r#"{"code":-32600,"message":"codex account authentication required to read rate limits"}"#;
    let limits = format!(r#""error":{refusal}"#);
    let run = |changes: &[(&str, &str)]| {
        run(Agent::Codex, CODEX, changes, |dir| {
            write_schema(dir, |_| true, &json!({}))
        })
    };
    for (answer, verdict) in [
        (r#""nothing":0"#, Verdict::Mismatch),
        (r#""result":{}"#, Verdict::Mismatch),
        (
            r#""error":{"code":-32601,"message":"Method not found"}"#,
            Verdict::Mismatch,
        ),
        (
            r#""error":{"code":-32600,"message":"Invalid request: unknown variant"}"#,
            Verdict::Mismatch,
        ),
        (
            r#""error":{"code":-32600,"message":"try again later"}"#,
            Verdict::Unchecked,
        ),
    ] {
        let report = run(&[(&limits, answer)]);
        assert_eq!(report.verdict(), verdict, "{answer} {report:?}");
    }
    for (request, answer) in [
        ("initialize", r#""result":{"userAgent":"codex"}"#),
        (
            "config/read",
            r#""result":{"config":{"mcp_servers":{}},"layers":[]}"#,
        ),
        (
            "account/read",
            r#""result":{"account":null,"requiresOpenaiAuth":true}"#,
        ),
    ] {
        let report = run(&[(answer, r#""result":{}"#)]);
        let wanted = format!("{request} answers in a shape the app does not read: {{}}");
        assert!(mismatches(&report).contains(&wanted.as_str()), "{report:?}");
    }
}

#[test]
fn a_start_that_root_may_not_use_leaves_the_check_unfinished() {
    for (as_root, verdict) in [(false, Verdict::Fits), (true, Verdict::Unchecked)] {
        let dir = tempfile::tempdir().expect("dir");
        let path = stand_in(dir.path(), &CLAUDE.replace("<token source>", "none"));
        let program =
            Program::new(&path, &dir.path().join("home"), Duration::from_secs(20)).expect("home");
        let mut report = Report::default();
        claude::check(&program, VERSION, as_root, &mut report);
        assert_eq!(report.verdict(), verdict, "{report:?}");
        assert_eq!(mismatches(&report), Vec::<&str>::new());
    }
}

/// Returns whether a process still runs.
fn runs(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| !stat.rsplit(')').next().unwrap_or("").starts_with(" Z"))
}

#[test]
fn ending_a_program_ends_what_it_started() {
    for body in [
        "sleep 300 &\necho \"{\\\"pid\\\":\\\"$!\\\"}\"\nwait",
        "sleep 300 &\necho \"{\\\"pid\\\":\\\"$!\\\"}\"",
    ] {
        let dir = tempfile::tempdir().expect("dir");
        let path = stand_in(dir.path(), &format!("#!/bin/sh\n{body}\n"));
        let program =
            Program::new(&path, &dir.path().join("home"), Duration::from_secs(20)).expect("home");
        let mut running = program.start(&[]).expect("start");
        let deadline = running.deadline();
        let program::Next::Frame(frame) = running.next(deadline) else {
            panic!("no pid");
        };
        let pid = frame["pid"].as_str().expect("pid");
        assert!(runs(pid));
        running.stop();
        let ended = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !runs(pid)
        });
        assert!(ended, "the grandchild outlived the program");
    }
}
