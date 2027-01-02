export type ThreadEvent = { "type": "opened", folder: string, replay: boolean, } | { "type": "ready", model: string | null, } | { "type": "user_message", text: string, } | { "type": "turn_started" } | { "type": "turn_ended", outcome: Outcome, error: string | null, } | { "type": "item_started", id: string, kind: RowKind, title: string, input: string | null, } | { "type": "text", id: string, part: TextPart, text: string, replace: boolean, } | { "type": "item_ended", id: string, outcome: Outcome, output: string | null, error: string | null, } | { "type": "approval_asked", request: string, tool: string, title: string | null, input: string, reason: string | null, } | { "type": "question_asked", request: string, questions: Array<AskedQuestion>, } | { "type": "request_closed", request: string, result: RequestResult, } | { "type": "notice", text: string, } | { "type": "problem", text: string, } | { "type": "ended", expected: boolean, };

export type RowKind = "message" | "reasoning" | "tool";

export type TextPart = "body" | "input" | "output";

export type Outcome = "completed" | "interrupted" | "failed" | "declined";

export type RequestResult = "allowed" | "denied" | "answered" | "withdrawn";

export type AskedQuestion = { header: string, question: string, options: Array<AskedOption>, multiSelect: boolean, };

export type AskedOption = { label: string, description: string | null, };

export type Verdict = "allow" | "deny";
