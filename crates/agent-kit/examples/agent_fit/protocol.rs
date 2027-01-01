use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::report::readable;

const ERRORS_SHOWN: usize = 3;

/// The protocol a Codex release says it speaks.
pub struct Protocol {
    requests: Value,
    responses: Vec<(&'static str, Value)>,
    words: BTreeSet<String>,
}

const MESSAGES: [&str; 4] = [
    "ClientRequest.json",
    "ClientNotification.json",
    "ServerRequest.json",
    "ServerNotification.json",
];

const ANSWERS: [(&str, &str); 2] = [
    (
        "item/commandExecution/requestApproval",
        "CommandExecutionRequestApprovalResponse.json",
    ),
    (
        "item/fileChange/requestApproval",
        "FileChangeRequestApprovalResponse.json",
    ),
];

/// Returns the string literals of `source`, outside its tests, that look like protocol names.
pub fn methods_in(source: &str) -> BTreeSet<String> {
    let shipped = source.split("\n#[cfg(test)]\nmod ").next().unwrap_or("");
    let is_method = |s: &str| {
        s.contains('/')
            && s.split('/')
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphabetic()))
    };
    shipped
        .lines()
        .flat_map(|line| line.split('"').skip(1).step_by(2))
        .filter(|s| is_method(s))
        .map(str::to_owned)
        .collect()
}

/// Collects every word a schema fixes: its method names and the values of its enumerations.
fn collect_words(schema: &Value, out: &mut BTreeSet<String>) {
    match schema {
        Value::Object(map) => {
            let listed = map.get("enum").and_then(Value::as_array);
            let fixed = map.get("const").into_iter();
            out.extend(
                listed
                    .into_iter()
                    .flatten()
                    .chain(fixed)
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            );
            map.values().for_each(|v| collect_words(v, out));
        }
        Value::Array(list) => list.iter().for_each(|v| collect_words(v, out)),
        _ => {}
    }
}

/// Returns the methods one message of a message schema stands for.
fn method_names(message: &Value) -> impl Iterator<Item = &str> {
    message
        .pointer("/properties/method/enum")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// Makes every object schema refuse a field it does not name.
fn refuse_unnamed_fields(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            if map.get("properties").is_some_and(Value::is_object)
                && map.get("type").and_then(Value::as_str) == Some("object")
            {
                map.entry("additionalProperties").or_insert(json!(false));
            }
            map.values_mut().for_each(refuse_unnamed_fields);
        }
        Value::Array(list) => list.iter_mut().for_each(refuse_unnamed_fields),
        _ => {}
    }
}

/// Returns what in `value` a schema refuses.
fn refused(schema: &Value, value: &Value) -> Result<Vec<String>, String> {
    let validator = jsonschema::options()
        .build(schema)
        .map_err(|e| format!("the schema does not compile: {}", readable(&e.to_string())))?;
    Ok(validator
        .iter_errors(value)
        .take(ERRORS_SHOWN)
        .map(|e| {
            let at = e.instance_path().to_string();
            let at = if at.is_empty() { "/" } else { &at };
            format!("{at}: {}", readable(&e.to_string()))
        })
        .collect())
}

impl Protocol {
    /// Reads the schema files a release wrote to `folder`.
    pub fn read(folder: &Path) -> Result<Self, String> {
        let load = |name: &str| -> Result<Value, String> {
            let text = std::fs::read_to_string(folder.join(name))
                .map_err(|_| format!("the protocol description has no {name}"))?;
            let mut schema: Value = serde_json::from_str(&text)
                .map_err(|_| format!("the protocol description's {name} is not JSON"))?;
            refuse_unnamed_fields(&mut schema);
            Ok(schema)
        };
        let mut words = BTreeSet::new();
        for name in MESSAGES {
            collect_words(&load(name)?, &mut words);
        }
        let mut responses = Vec::new();
        for (method, name) in ANSWERS {
            responses.push((method, load(name)?));
        }
        Ok(Self {
            requests: load(MESSAGES[0])?,
            responses,
            words,
        })
    }

    /// Returns the names in `used` the release does not have.
    pub fn missing(&self, used: &BTreeSet<String>) -> Vec<String> {
        used.difference(&self.words).cloned().collect()
    }

    /// Returns what the release would refuse in a request the app sends.
    pub fn request_errors(&self, frame: &Value) -> Result<Vec<String>, String> {
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        let message = self
            .requests
            .get("oneOf")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|m| method_names(m).any(|name| name == method));
        let Some(Value::Object(message)) = message else {
            return Ok(vec!["the app cannot send it any more".to_owned()]);
        };
        let mut schema: Map<String, Value> = message.clone();
        if let Some(definitions) = self.requests.get("definitions") {
            schema.insert("definitions".to_owned(), definitions.clone());
        }
        refused(&Value::Object(schema), frame)
    }

    /// Returns what the release would refuse in the app's answer to `method`.
    pub fn answer_errors(&self, method: &str, result: &Value) -> Result<Vec<String>, String> {
        match self.responses.iter().find(|(name, _)| *name == method) {
            Some((_, schema)) => refused(schema, result),
            None => Err(format!("no answer is described for {method}")),
        }
    }
}
