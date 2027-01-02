use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// One thing the window is told about its thread, already redacted.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ThreadEvent {
    Opened {
        folder: String,
        replay: bool,
    },
    Ready {
        model: Option<String>,
    },
    UserMessage {
        text: String,
    },
    TurnStarted,
    TurnEnded {
        outcome: Outcome,
        error: Option<String>,
    },
    ItemStarted {
        id: String,
        kind: RowKind,
        title: String,
        input: Option<String>,
    },
    Text {
        id: String,
        part: TextPart,
        text: String,
        replace: bool,
    },
    ItemEnded {
        id: String,
        outcome: Outcome,
        output: Option<String>,
        error: Option<String>,
    },
    ApprovalAsked {
        request: String,
        tool: String,
        title: Option<String>,
        input: String,
        reason: Option<String>,
    },
    QuestionAsked {
        request: String,
        questions: Vec<AskedQuestion>,
    },
    RequestClosed {
        request: String,
        result: RequestResult,
    },
    Notice {
        text: String,
    },
    Problem {
        text: String,
    },
    Ended {
        expected: bool,
    },
}

/// What a transcript row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RowKind {
    Message,
    Reasoning,
    Tool,
}

/// Which part of a row a piece of text belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum TextPart {
    Body,
    Input,
    Output,
}

/// How a turn or a row ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Interrupted,
    Failed,
    Declined,
}

/// How an approval or a question was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RequestResult {
    Allowed,
    Denied,
    Answered,
    Withdrawn,
}

/// One question the agent asks.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AskedQuestion {
    pub header: String,
    pub question: String,
    pub options: Vec<AskedOption>,
    pub multi_select: bool,
}

/// One answer the agent offers.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AskedOption {
    pub label: String,
    pub description: Option<String>,
}

/// The user's answer to an approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Allow,
    Deny,
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW_TYPES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/ui/src/contract.ts");

    /// Writes the window's types from the Rust ones.
    fn generated() -> String {
        let cfg = ts_rs::Config::default();
        let types = [
            ThreadEvent::decl(&cfg),
            RowKind::decl(&cfg),
            TextPart::decl(&cfg),
            Outcome::decl(&cfg),
            RequestResult::decl(&cfg),
            AskedQuestion::decl(&cfg),
            AskedOption::decl(&cfg),
            Verdict::decl(&cfg),
        ];
        types.map(|t| format!("export {t}\n")).join("\n")
    }

    #[test]
    fn the_windows_types_are_the_rust_types() {
        if std::env::var_os("UPDATE_CONTRACT").is_some() {
            std::fs::write(WINDOW_TYPES, generated()).expect("written");
        }
        let shown = std::fs::read_to_string(WINDOW_TYPES).unwrap_or_default();
        assert!(
            shown == generated(),
            "run UPDATE_CONTRACT=1 cargo test to rewrite ui/src/contract.ts"
        );
    }
}
