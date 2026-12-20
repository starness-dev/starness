//! Canonical conversation IR owned by `starness-ir`.
//!
//! [`CanonicalMessage`] serializes as `{ "role": "...", "parts": [...] }` using snake_case
//! externally tagged [`ContentPart`] variants (avoiding `#[serde(flatten)]` and internally tagged
//! numeric enums so `serde_json/arbitrary_precision` round-trips cleanly). Provider adapters such as
//! `genai` in `starness-runtime` translate into this schema at the edge; unrecognized or opaque
//! provider blocks (e.g. Anthropic `redacted_thinking`, OpenRouter `reasoning_details`) round-trip
//! losslessly through [`ContentPart::Custom`].

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

impl MessageRole {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Thought {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signatures: Option<Vec<String>>,
    },
    ToolResult {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        content: Value,
        #[serde(default)]
        is_error: bool,
    },
    Binary {
        content_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        data_url_or_ref: String,
    },
    Custom {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_name: Option<String>,
        data: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalMessage {
    pub role: MessageRole,
    #[serde(default)]
    pub parts: Vec<ContentPart>,
}

impl CanonicalMessage {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: MessageRole::System,
            parts: vec![ContentPart::Text { text: text.into() }],
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            parts: vec![ContentPart::Text { text: text.into() }],
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            parts: vec![ContentPart::Text { text: text.into() }],
        }
    }

    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn thought_text(&self) -> Option<String> {
        let joined: Vec<&str> = self
            .parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Thought { text, .. } if !text.is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (!joined.is_empty()).then(|| joined.join("\n"))
    }

    pub fn tool_calls(&self) -> Vec<ToolCallRecord> {
        self.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolCall {
                    call_id,
                    name,
                    arguments,
                    thought_signatures,
                } => Some(ToolCallRecord {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    thought_signatures: thought_signatures.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    pub fn tool_results(&self) -> Vec<ToolResultRecord> {
        self.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolResult {
                    call_id,
                    name,
                    content,
                    is_error,
                } => Some(ToolResultRecord {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    content: content.clone(),
                    is_error: *is_error,
                }),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signatures: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResultRecord {
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub content: Value,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedToolCall {
    pub call: ToolCallRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResultRecord>,
}

pub fn pair_tool_results(messages: &[CanonicalMessage]) -> Vec<PairedToolCall> {
    let mut results_by_id: HashMap<&str, ToolResultRecord> = HashMap::new();
    for msg in messages {
        for part in &msg.parts {
            if let ContentPart::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } = part
                && !call_id.is_empty()
            {
                results_by_id.entry(call_id.as_str()).or_insert_with(|| {
                    ToolResultRecord {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        content: content.clone(),
                        is_error: *is_error,
                    }
                });
            }
        }
    }

    let mut paired = Vec::new();
    for msg in messages {
        for part in &msg.parts {
            if let ContentPart::ToolCall {
                call_id,
                name,
                arguments,
                thought_signatures,
            } = part
            {
                let result = if !call_id.is_empty() {
                    results_by_id.get(call_id.as_str()).cloned()
                } else {
                    None
                };
                paired.push(PairedToolCall {
                    call: ToolCallRecord {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        thought_signatures: thought_signatures.clone(),
                    },
                    result,
                });
            }
        }
    }
    paired
}

pub fn unpaired_tool_calls(messages: &[CanonicalMessage]) -> Vec<ToolCallRecord> {
    let mut seen_results: HashSet<&str> = HashSet::new();
    for msg in messages {
        for part in &msg.parts {
            if let ContentPart::ToolResult { call_id, .. } = part
                && !call_id.is_empty()
            {
                seen_results.insert(call_id.as_str());
            }
        }
    }

    let mut unpaired = Vec::new();
    for msg in messages {
        for part in &msg.parts {
            if let ContentPart::ToolCall {
                call_id,
                name,
                arguments,
                thought_signatures,
            } = part
                && (call_id.is_empty() || !seen_results.contains(call_id.as_str()))
            {
                unpaired.push(ToolCallRecord {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    thought_signatures: thought_signatures.clone(),
                });
            }
        }
    }
    unpaired
}

pub fn synthesize_cancelled_results(
    messages: &[CanonicalMessage],
    reason: &str,
) -> Option<CanonicalMessage> {
    let missing = unpaired_tool_calls(messages);
    if missing.is_empty() {
        return None;
    }
    let parts = missing
        .into_iter()
        .map(|tc| ContentPart::ToolResult {
            call_id: tc.call_id,
            name: Some(tc.name),
            content: json!({
                "cancelled": true,
                "reason": reason,
            }),
            is_error: true,
        })
        .collect();
    Some(CanonicalMessage {
        role: MessageRole::Tool,
        parts,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Pending,
    Running,
    Ok,
    Error,
    Cancelled,
}

impl ToolCallStatus {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" | "queued" => Self::Pending,
            "running" | "in_progress" | "calling" => Self::Running,
            "error" | "failed" | "err" => Self::Error,
            "cancelled" | "canceled" => Self::Cancelled,
            _ => Self::Ok,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub name: String,
    pub status: ToolCallStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedMessage {
    pub role: MessageRole,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<NormalizedToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default)]
    pub is_error: bool,
}

fn attach_tool_result_by_call_id(
    msgs: &mut [NormalizedMessage],
    call_id: &str,
    content: &Value,
    is_error: bool,
) -> bool {
    if call_id.is_empty() {
        return false;
    }
    for msg in msgs.iter_mut().rev() {
        if msg.role != MessageRole::Assistant {
            continue;
        }
        if let Some(tc) = msg
            .tool_calls
            .iter_mut()
            .find(|tc| tc.call_id.as_deref() == Some(call_id))
        {
            tc.output = Some(content.clone());
            tc.is_error = is_error;
            tc.status = if is_error {
                ToolCallStatus::Error
            } else {
                ToolCallStatus::Ok
            };
            return true;
        }
    }
    false
}

fn format_tool_value(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn attachment_label(name: Option<&str>, content_type: Option<&str>, path: Option<&str>, url: Option<&str>) -> String {
    if let Some(n) = name.filter(|s| !s.is_empty()) {
        return n.to_owned();
    }
    if let Some(p) = path.filter(|s| !s.is_empty())
        && let Some(base) = p.rsplit(['/', '\\']).next().filter(|s| !s.is_empty())
    {
        return base.to_owned();
    }
    if let Some(ct) = content_type.filter(|s| !s.is_empty()) {
        return ct.to_owned();
    }
    if let Some(u) = url.filter(|s| !s.is_empty()) {
        return u.to_owned();
    }
    "attachment".to_owned()
}

fn try_decode_canonical(value: &Value) -> Option<CanonicalMessage> {
    let obj = value.as_object()?;
    if obj.get("parts").is_some_and(Value::is_array) {
        return serde_json::from_value(value.clone()).ok();
    }
    let raw = obj.get("raw")?;
    if raw.get("parts").is_some_and(Value::is_array) {
        return serde_json::from_value(raw.clone()).ok();
    }
    None
}

fn push_canonical_message(out: &mut Vec<NormalizedMessage>, msg: CanonicalMessage) {
    let mut text_parts = Vec::new();
    let mut reasoning_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut attachments = Vec::new();
    let mut standalone_results = Vec::new();
    let mut attached_any = false;

    for part in msg.parts {
        match part {
            ContentPart::Text { text } => {
                if !text.is_empty() {
                    text_parts.push(text);
                }
            }
            ContentPart::Thought { text, .. } => {
                if !text.is_empty() {
                    reasoning_parts.push(text);
                }
            }
            ContentPart::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                tool_calls.push(NormalizedToolCall {
                    call_id: (!call_id.is_empty()).then_some(call_id),
                    name,
                    status: ToolCallStatus::Pending,
                    arguments: Some(arguments),
                    output: None,
                    is_error: false,
                });
            }
            ContentPart::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => {
                if attach_tool_result_by_call_id(out, &call_id, &content, is_error) {
                    attached_any = true;
                } else {
                    standalone_results.push(NormalizedMessage {
                        role: MessageRole::Tool,
                        text: format_tool_value(&content),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        attachments: Vec::new(),
                        tool_name: name,
                        call_id: (!call_id.is_empty()).then_some(call_id),
                        is_error,
                    });
                }
            }
            ContentPart::Binary {
                content_type,
                name,
                data_url_or_ref,
            } => {
                attachments.push(attachment_label(
                    name.as_deref(),
                    Some(content_type.as_str()),
                    None,
                    Some(data_url_or_ref.as_str()),
                ));
            }
            ContentPart::Custom { .. } => {}
        }
    }

    let has_primary_content = !text_parts.is_empty()
        || !reasoning_parts.is_empty()
        || !tool_calls.is_empty()
        || !attachments.is_empty();
    if has_primary_content || (!attached_any && standalone_results.is_empty()) {
        out.push(NormalizedMessage {
            role: msg.role,
            text: text_parts.join("\n"),
            reasoning: (!reasoning_parts.is_empty()).then(|| reasoning_parts.join("\n")),
            tool_calls,
            attachments,
            tool_name: None,
            call_id: None,
            is_error: false,
        });
    }
    out.extend(standalone_results);
}

fn push_tool_result_object(out: &mut Vec<NormalizedMessage>, obj: &serde_json::Map<String, Value>) {
    let call_id = obj
        .get("call_id")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let tool_name = obj
        .get("fn_name")
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let content = obj
        .get("content")
        .or_else(|| obj.get("text"))
        .unwrap_or(&Value::Null);
    let is_error = obj
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if !attach_tool_result_by_call_id(out, call_id, content, is_error) {
        out.push(NormalizedMessage {
            role: MessageRole::Tool,
            text: format_tool_value(content),
            reasoning: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            tool_name,
            call_id: (!call_id.is_empty()).then_some(call_id.to_owned()),
            is_error,
        });
    }
}

pub fn normalize_conversation(raw_messages: &[Value]) -> Vec<NormalizedMessage> {
    let mut out = Vec::new();

    for item in raw_messages {
        if let Some(canonical) = try_decode_canonical(item) {
            push_canonical_message(&mut out, canonical);
            continue;
        }

        let Some(obj) = item.as_object() else {
            continue;
        };

        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .and_then(MessageRole::parse)
            .unwrap_or(MessageRole::Assistant);

        if role == MessageRole::Tool {
            if let Some(results) = obj.get("results").and_then(Value::as_array) {
                for res in results {
                    if let Some(ro) = res.as_object() {
                        push_tool_result_object(&mut out, ro);
                    }
                }
            } else {
                push_tool_result_object(&mut out, obj);
            }
            continue;
        }

        let text = obj
            .get("text")
            .or_else(|| obj.get("content"))
            .map(format_tool_value)
            .unwrap_or_default();
        let reasoning = obj
            .get("reasoning")
            .or_else(|| obj.get("thought"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let mut tool_calls = Vec::new();
        if let Some(raw_tcs) = obj.get("tool_calls").and_then(Value::as_array) {
            for raw_tc in raw_tcs {
                let Some(tc) = raw_tc.as_object() else {
                    continue;
                };
                let call_id = tc
                    .get("call_id")
                    .or_else(|| tc.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let name = tc
                    .get("name")
                    .or_else(|| tc.get("fn_name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let is_error = tc.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let status = tc
                    .get("status")
                    .and_then(Value::as_str)
                    .map(ToolCallStatus::parse)
                    .unwrap_or(if is_error {
                        ToolCallStatus::Error
                    } else {
                        ToolCallStatus::Ok
                    });
                let arguments = tc
                    .get("arguments")
                    .or_else(|| tc.get("args"))
                    .or_else(|| tc.get("fn_arguments"))
                    .cloned();
                let output = tc.get("output").or_else(|| tc.get("result")).cloned();
                tool_calls.push(NormalizedToolCall {
                    call_id,
                    name,
                    status,
                    arguments,
                    output,
                    is_error,
                });
            }
        }

        let mut attachments = Vec::new();
        if let Some(raw_atts) = obj.get("attachments").and_then(Value::as_array) {
            for att in raw_atts {
                if let Some(ao) = att.as_object() {
                    attachments.push(attachment_label(
                        ao.get("name").and_then(Value::as_str),
                        ao.get("mime")
                            .or_else(|| ao.get("content_type"))
                            .and_then(Value::as_str),
                        ao.get("path").and_then(Value::as_str),
                        ao.get("url").and_then(Value::as_str),
                    ));
                }
            }
        }

        out.push(NormalizedMessage {
            role,
            text,
            reasoning,
            tool_calls,
            attachments,
            tool_name: None,
            call_id: None,
            is_error: false,
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_message_serde_round_trips_all_parts_with_numbers() {
        let msg = CanonicalMessage {
            role: MessageRole::Assistant,
            parts: vec![
                ContentPart::Thought {
                    text: "Inspecting workspace".to_owned(),
                    signature: Some("sig_123".to_owned()),
                },
                ContentPart::Text {
                    text: "Running checks".to_owned(),
                },
                ContentPart::ToolCall {
                    call_id: "c1".to_owned(),
                    name: "bash".to_owned(),
                    arguments: json!({"timeout_ms": 5000, "retries": 2}),
                    thought_signatures: Some(vec!["sig_tc".to_owned()]),
                },
                ContentPart::ToolResult {
                    call_id: "c1".to_owned(),
                    name: Some("bash".to_owned()),
                    content: json!({"exit_code": 0, "duration": 1.25}),
                    is_error: false,
                },
                ContentPart::Binary {
                    content_type: "image/png".to_owned(),
                    name: Some("shot.png".to_owned()),
                    data_url_or_ref: "data:image/png;base64,aGVsbG8=".to_owned(),
                },
                ContentPart::Custom {
                    provider: Some("anthropic".to_owned()),
                    model_name: Some("claude-haiku-5-5".to_owned()),
                    data: json!({"type": "redacted_thinking", "data": "enc_123", "index": 0}),
                },
            ],
        };

        let val = serde_json::to_value(&msg).expect("serialize");
        let decoded: CanonicalMessage = serde_json::from_value(val).expect("deserialize");
        assert_eq!(decoded, msg);
        assert!(!msg.text().contains("enc_123"));
        assert!(!msg.text().contains("redacted_thinking"));

        let normalized = normalize_conversation(&[serde_json::to_value(&msg).expect("to_value")]);
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].text, "Running checks");
        assert_eq!(
            normalized[0].reasoning.as_deref(),
            Some("Inspecting workspace")
        );
        assert_eq!(normalized[0].tool_calls.len(), 1);
        assert_eq!(normalized[1].role, MessageRole::Tool);
        assert!(
            normalized
                .iter()
                .all(|m| !m.text.contains("enc_123") && !m.text.contains("redacted_thinking"))
        );
    }

    #[test]
    fn pairs_unpaired_and_synthesizes_cancelled_results_strictly_by_call_id() {
        let messages = vec![
            CanonicalMessage {
                role: MessageRole::Assistant,
                parts: vec![
                    ContentPart::ToolCall {
                        call_id: "call_a".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({"command": "echo a"}),
                        thought_signatures: None,
                    },
                    ContentPart::ToolCall {
                        call_id: "call_b".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({"command": "echo b"}),
                        thought_signatures: None,
                    },
                ],
            },
            CanonicalMessage {
                role: MessageRole::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: "call_b".to_owned(),
                    name: Some("bash".to_owned()),
                    content: json!({"stdout": "b"}),
                    is_error: false,
                }],
            },
        ];

        let paired = pair_tool_results(&messages);
        assert_eq!(paired.len(), 2);
        assert!(paired[0].result.is_none());
        assert_eq!(
            paired[1].result.as_ref().map(|r| r.call_id.as_str()),
            Some("call_b")
        );

        let unpaired = unpaired_tool_calls(&messages);
        assert_eq!(unpaired.len(), 1);
        assert_eq!(unpaired[0].call_id, "call_a");

        let cancelled =
            synthesize_cancelled_results(&messages, "user interrupted").expect("cancelled msg");
        assert_eq!(cancelled.role, MessageRole::Tool);
        let results = cancelled.tool_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].call_id, "call_a");
        assert!(results[0].is_error);
        assert_eq!(results[0].content["cancelled"], true);

        let mut completed = messages;
        completed.push(cancelled);
        assert!(unpaired_tool_calls(&completed).is_empty());
        assert!(synthesize_cancelled_results(&completed, "noop").is_none());
    }

    #[test]
    fn normalize_conversation_uses_exact_call_id_and_explicit_is_error() {
        let raw = vec![
            json!({
                "role": "assistant",
                "parts": [
                    {
                        "tool_call": {
                            "call_id": "call_1",
                            "name": "read_file",
                            "arguments": {"path": "a.txt"}
                        }
                    },
                    {
                        "tool_call": {
                            "call_id": "call_2",
                            "name": "read_file",
                            "arguments": {"path": "b.txt"}
                        }
                    }
                ]
            }),
            json!({
                "role": "tool",
                "call_id": "call_2",
                "fn_name": "read_file",
                "content": {"error": "none", "ok": true},
                "is_error": false
            }),
            json!({
                "role": "tool",
                "call_id": "call_999",
                "fn_name": "read_file",
                "content": "unmatched output",
                "is_error": true
            }),
        ];

        let normalized = normalize_conversation(&raw);
        assert_eq!(normalized.len(), 2);

        let tcs = &normalized[0].tool_calls;
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0].call_id.as_deref(), Some("call_1"));
        assert!(tcs[0].output.is_none());
        assert_eq!(tcs[0].status, ToolCallStatus::Pending);

        assert_eq!(tcs[1].call_id.as_deref(), Some("call_2"));
        assert_eq!(tcs[1].output, Some(json!({"error": "none", "ok": true})));
        assert!(!tcs[1].is_error);
        assert_eq!(tcs[1].status, ToolCallStatus::Ok);

        assert_eq!(normalized[1].role, MessageRole::Tool);
        assert_eq!(normalized[1].call_id.as_deref(), Some("call_999"));
        assert!(normalized[1].is_error);
        assert_eq!(normalized[1].text, "unmatched output");
    }

    #[test]
    fn normalize_conversation_does_not_hijack_tool_result_by_name_when_call_id_missing() {
        let raw = vec![
            json!({
                "role": "assistant",
                "parts": [{
                    "tool_call": {
                        "call_id": "call_1",
                        "name": "bash",
                        "arguments": {"cmd": "ls"}
                    }
                }]
            }),
            json!({
                "role": "tool",
                "fn_name": "bash",
                "content": "missing id result"
            }),
        ];

        let normalized = normalize_conversation(&raw);
        assert_eq!(normalized.len(), 2);
        assert!(normalized[0].tool_calls[0].output.is_none());
        assert_eq!(normalized[1].role, MessageRole::Tool);
        assert_eq!(normalized[1].tool_name.as_deref(), Some("bash"));
    }

    #[test]
    fn out_of_order_parallel_same_name_calls_pair_and_cancel_in_order() {
        let messages = vec![
            CanonicalMessage {
                role: MessageRole::Assistant,
                parts: vec![
                    ContentPart::ToolCall {
                        call_id: "call_1".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({"cmd": "echo 1"}),
                        thought_signatures: None,
                    },
                    ContentPart::ToolCall {
                        call_id: "call_2".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({"cmd": "echo 2"}),
                        thought_signatures: None,
                    },
                    ContentPart::ToolCall {
                        call_id: "call_3".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({"cmd": "echo 3"}),
                        thought_signatures: None,
                    },
                ],
            },
            CanonicalMessage {
                role: MessageRole::Tool,
                parts: vec![
                    ContentPart::ToolResult {
                        call_id: "call_3".to_owned(),
                        name: Some("bash".to_owned()),
                        content: json!({"stdout": "3"}),
                        is_error: false,
                    },
                    ContentPart::ToolResult {
                        call_id: "call_1".to_owned(),
                        name: Some("bash".to_owned()),
                        content: json!({"stderr": "boom"}),
                        is_error: true,
                    },
                ],
            },
        ];

        let paired = pair_tool_results(&messages);
        assert_eq!(paired.len(), 3);
        assert_eq!(paired[0].result.as_ref().unwrap().call_id, "call_1");
        assert!(paired[0].result.as_ref().unwrap().is_error);
        assert!(paired[1].result.is_none());
        assert_eq!(paired[2].result.as_ref().unwrap().call_id, "call_3");
        assert!(!paired[2].result.as_ref().unwrap().is_error);

        let cancelled =
            synthesize_cancelled_results(&messages, "interrupted").expect("cancelled msg");
        let cancelled_ids: Vec<_> = cancelled
            .tool_results()
            .into_iter()
            .map(|r| r.call_id)
            .collect();
        assert_eq!(cancelled_ids, vec!["call_2"]);

        let raw: Vec<Value> = messages
            .iter()
            .map(|m| serde_json::to_value(m).unwrap())
            .collect();
        let norm = normalize_conversation(&raw);
        assert_eq!(norm.len(), 1);
        assert_eq!(norm[0].tool_calls[0].output, Some(json!({"stderr": "boom"})));
        assert!(norm[0].tool_calls[0].is_error);
        assert!(norm[0].tool_calls[1].output.is_none());
        assert_eq!(norm[0].tool_calls[1].status, ToolCallStatus::Pending);
        assert_eq!(norm[0].tool_calls[2].output, Some(json!({"stdout": "3"})));
        assert!(!norm[0].tool_calls[2].is_error);
    }

    #[test]
    fn normalize_conversation_handles_legacy_batches_attachments_empty_parts_and_empty_call_id() {
        let raw = vec![
            json!({
                "role": "assistant",
                "parts": [
                    { "tool_call": { "call_id": "c1", "name": "bash", "arguments": {} } },
                    { "tool_call": { "call_id": "c2", "name": "read_file", "arguments": {} } }
                ]
            }),
            json!({
                "role": "tool",
                "results": [
                    { "call_id": "c2", "fn_name": "read_file", "content": {"ok": true}, "is_error": false },
                    { "call_id": "c1", "fn_name": "bash", "content": {"stderr": "fail"}, "is_error": true },
                    { "call_id": "", "fn_name": "bash", "content": "anonymous result", "is_error": false }
                ]
            }),
            json!({
                "role": "user",
                "text": "See attached",
                "attachments": [
                    { "name": "report.pdf", "content_type": "application/pdf" }
                ]
            }),
            json!({
                "role": "assistant",
                "parts": []
            }),
        ];

        let norm = normalize_conversation(&raw);
        assert_eq!(norm[0].tool_calls[0].call_id.as_deref(), Some("c1"));
        assert!(norm[0].tool_calls[0].is_error);
        assert_eq!(norm[0].tool_calls[1].call_id.as_deref(), Some("c2"));
        assert!(!norm[0].tool_calls[1].is_error);
        assert!(
            norm.iter()
                .any(|m| m.role == MessageRole::Tool && m.text == "anonymous result")
        );
        assert!(
            norm.iter()
                .any(|m| m.role == MessageRole::User && m.attachments.len() == 1)
        );
        assert!(
            norm.iter()
                .any(|m| m.role == MessageRole::Assistant && m.text.is_empty() && m.tool_calls.is_empty())
        );
    }
}
