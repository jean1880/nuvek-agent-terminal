use agent_core::catalog::{parse_claude_initialize, parse_codex_models};
use agent_core::delegation::SERVER_NAME;
use agent_core::quota::codex_signed_out;
use serde_json::Value;

use crate::report::{readable, Trouble};

const CLAUDE_REFUSALS: [(&str, &str); 3] = [
    ("mcp_toggle", "Connection closed"),
    ("mcp_reconnect", "Connection closed"),
    (
        "get_task_output",
        "get_task_output: no shell or Monitor task with that task_id in this session",
    ),
];

const CODEX_REFUSALS: [(&str, &str); 1] = [(
    "account/rateLimits/read",
    "codex account authentication required to read rate limits",
)];

const UNKNOWN_REQUEST: [&str; 8] = [
    "unsupported",
    "unknown",
    "unrecognized",
    "not found",
    "not supported",
    "invalid request",
    "invalid type",
    "missing field",
];

const PROTOCOL_CODES: [i64; 3] = [-32700, -32601, -32602];

/// Returns whether `refusals` lists exactly this refusal of `request`.
fn expected(refusals: &[(&str, &str)], request: &str, message: &str) -> bool {
    refusals.contains(&(request, message))
}

/// Returns whether a refusal is about the request itself.
fn about_the_request(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    UNKNOWN_REQUEST.iter().any(|w| message.contains(w))
}

/// Returns the trouble with a refusal that no list expects.
fn unexpected_refusal(request: &str, error: &Value, gone: bool) -> Trouble {
    let why = readable(&error.to_string());
    if gone {
        Trouble::Mismatch(format!("the request {request} is gone or changed: {why}"))
    } else {
        Trouble::Unchecked(format!(
            "{request} is refused for a reason the check does not know: {why}"
        ))
    }
}

/// Returns whether `value` has a whole number at `key`.
fn counts(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(Value::is_u64)
}

/// Returns whether `value` has words at `path`.
fn says(value: &Value, path: &str) -> bool {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

/// Returns whether a Claude answer has the shape the app reads, or nothing where none is expected.
fn claude_shape(subtype: &str, sent: &Value, frame: &Value, body: &Value) -> Option<bool> {
    let list = |key: &str| body.get(key).and_then(Value::as_array);
    Some(match subtype {
        "mcp_status" => list("mcpServers").is_some_and(|servers| {
            servers.iter().any(|s| {
                s.get("name").and_then(Value::as_str) == Some(SERVER_NAME) && says(s, "/status")
            })
        }),
        "get_settings" => body.get("effective").is_some_and(Value::is_object),
        "list_models" => !parse_claude_initialize(frame).is_empty(),
        "file_suggestions" => list("suggestions").is_some(),
        "get_context_usage" => {
            counts(body, "totalTokens")
                && counts(body, "maxTokens")
                && list("categories").is_some_and(|all| all.iter().all(|c| says(c, "/name")))
        }
        "get_usage" => body
            .get("rate_limits")
            .is_some_and(|limits| limits.is_null() || limits.is_object()),
        "set_permission_mode" => {
            says(body, "/mode") && body.get("mode") == sent.pointer("/request/mode")
        }
        "set_model" => says(body, "/model"),
        "interrupt" => list("still_queued").is_some(),
        _ => return None,
    })
}

/// Judges what Claude answered to the control request `sent`.
pub fn judge_claude(sent: &Value, frame: &Value) -> Result<(), Trouble> {
    let null = Value::Null;
    let subtype = sent
        .pointer("/request/subtype")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let response = frame.get("response").unwrap_or(&null);
    match response.get("subtype").and_then(Value::as_str) {
        Some("error") => {
            let error = response.get("error").unwrap_or(&null);
            let message = error.as_str().unwrap_or_default();
            if expected(&CLAUDE_REFUSALS, subtype, message) {
                return Ok(());
            }
            let gone = response.get("error_code").and_then(Value::as_str)
                == Some("unsupported_request")
                || about_the_request(message);
            Err(unexpected_refusal(subtype, error, gone))
        }
        Some("success") => {
            let body = response.get("response").unwrap_or(&null);
            match claude_shape(subtype, sent, frame, body) {
                Some(true) => Ok(()),
                Some(false) => Err(Trouble::Mismatch(format!(
                    "{subtype} answers in a shape the app does not read: {}",
                    readable(&body.to_string())
                ))),
                None => Err(Trouble::Unchecked(format!(
                    "{subtype} succeeds where the check expects a refusal: {}",
                    readable(&body.to_string())
                ))),
            }
        }
        _ => Err(Trouble::Mismatch(format!(
            "{subtype} answers with neither success nor error: {}",
            readable(&response.to_string())
        ))),
    }
}

/// Returns whether a Codex result has the shape the app reads.
fn codex_shape(method: &str, result: &Value) -> bool {
    match method {
        "initialize" => says(result, "/userAgent"),
        "config/read" => result.get("config").is_some_and(Value::is_object),
        "thread/start" => says(result, "/thread/id"),
        "model/list" => !parse_codex_models(result).is_empty(),
        "account/read" => codex_signed_out(result),
        "account/rateLimits/read" => result.get("rateLimits").is_some_and(Value::is_object),
        _ => false,
    }
}

/// Judges what Codex answered to a request of `method`.
pub fn judge_codex(method: &str, frame: &Value) -> Result<(), Trouble> {
    if let Some(error) = frame.get("error") {
        let message = error.get("message").and_then(Value::as_str).unwrap_or("");
        if expected(&CODEX_REFUSALS, method, message) {
            return Ok(());
        }
        let coded = error
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(|code| PROTOCOL_CODES.contains(&code));
        return Err(unexpected_refusal(
            method,
            error,
            coded || about_the_request(message),
        ));
    }
    match frame.get("result") {
        Some(result) if codex_shape(method, result) => Ok(()),
        Some(result) => Err(Trouble::Mismatch(format!(
            "{method} answers in a shape the app does not read: {}",
            readable(&result.to_string())
        ))),
        None => Err(Trouble::Mismatch(format!(
            "{method} answers with neither a result nor an error"
        ))),
    }
}
