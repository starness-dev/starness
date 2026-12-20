//! Harbor **ATIF (Agent Trajectory Interchange Format)** exporter.
//!
//! Converts Starness [`TraceRecord`] streams (already secret-scrubbed by [`TraceHub`]) and
//! [`UsageReport`] summaries into ATIF `trajectory.json` documents compatible with Harbor,
//! ATIF viewers, and GEPA reflection datasets.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use starness_ir::BuiltinService;

use crate::trace::{ProgressKind, TraceEvent, TraceRecord};
use crate::usage::UsageReport;

/// Default ATIF schema version emitted by Starness.
pub const ATIF_SCHEMA_VERSION: &str = "ATIF-v1.6";

/// Metadata passed when exporting a Starness run to ATIF.
#[derive(Debug, Clone, Default)]
pub struct AtifExportMeta {
    /// Unique session identifier (e.g. trial id or run id). Defaults to `<machine>-run`.
    pub session_id: Option<String>,
    /// Starness CLI / runtime version string.
    pub agent_version: Option<String>,
    /// Optional default model name if no `UsageRecorded` events were emitted.
    pub default_model: Option<String>,
    /// Optional notes or eval metadata attached at the trajectory root.
    pub notes: Option<String>,
    /// Optional extra key-value fields attached to `agent.extra`.
    pub agent_extra: Map<String, Value>,
}

/// Root ATIF trajectory document (`trajectory.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifTrajectory {
    pub schema_version: String,
    pub session_id: String,
    pub agent: AtifAgent,
    pub steps: Vec<AtifStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub final_metrics: AtifFinalMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Map<String, Value>>,
}

/// Agent identity block in an ATIF trajectory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifAgent {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Map<String, Value>>,
}

/// A single chronological step in an ATIF trajectory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifStep {
    pub step_id: u64,
    /// `"system"`, `"user"`, or `"agent"`.
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<AtifToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<AtifObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<AtifStepMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Map<String, Value>>,
}

/// A single tool call issued by an agent step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifToolCall {
    pub tool_call_id: String,
    pub function_name: String,
    pub arguments: Value,
}

/// Tool/environment observation results attached to a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifObservation {
    pub results: Vec<AtifObservationResult>,
}

/// One observation result linked to an optional `source_call_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifObservationResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_call_id: Option<String>,
    pub content: String,
}

/// Token and cost metrics for one agent step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AtifStepMetrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// Aggregate metrics across the full trajectory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AtifFinalMetrics {
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_cost_usd: f64,
    pub total_steps: u64,
}

#[derive(Default)]
struct InFlightService {
    state: String,
    src: String,
    started_t_ms: u64,
    input: Value,
    agent_text: String,
    agent_thought: String,
    stdout: String,
    stderr: String,
    logs: Vec<String>,
    model_name: Option<String>,
    metrics: Option<AtifStepMetrics>,
}

/// Converts an ordered slice of [`TraceRecord`]s and an optional [`UsageReport`] into an
/// [`AtifTrajectory`].
pub fn trace_records_to_atif(
    records: &[TraceRecord],
    usage_report: Option<&UsageReport>,
    meta: &AtifExportMeta,
) -> AtifTrajectory {
    let machine_id = records
        .first()
        .map(|r| r.machine.clone())
        .unwrap_or_else(|| "starness".to_owned());

    let session_id = meta
        .session_id
        .clone()
        .or_else(|| records.iter().find_map(|r| r.instance_id.clone()))
        .unwrap_or_else(|| format!("{machine_id}-run"));

    let mut steps: Vec<AtifStep> = Vec::new();
    let mut in_flight: HashMap<(Option<Vec<String>>, String), InFlightService> = HashMap::new();
    let mut first_model: Option<String> = None;
    let mut total_prompt_tokens: u64 = 0;
    let mut total_completion_tokens: u64 = 0;
    let mut total_cached_tokens: u64 = 0;
    let mut total_cost_usd: f64 = 0.0;
    let mut transitions_log: Vec<Value> = Vec::new();
    let mut final_states: Vec<String> = Vec::new();
    let mut final_status: Option<String> = None;
    let mut final_output: Option<Value> = None;
    let mut final_error: Option<String> = None;

    for rec in records {
        match &rec.event {
            TraceEvent::Started {
                states,
                context,
                status,
                ..
            } => {
                if rec.machine_path.is_none() {
                    final_states = states.clone();
                    final_status = Some(status.clone());
                    // If context carries a clear user instruction/prompt/ticket field, record an
                    // initial user step so ATIF viewers show the task prompt immediately.
                    if let Some(prompt_text) = extract_initial_prompt(context) {
                        let mut extra = Map::new();
                        extra.insert("starness_states".to_owned(), json!(states));
                        extra.insert("t_ms".to_owned(), json!(rec.t_ms));
                        steps.push(AtifStep {
                            step_id: (steps.len() + 1) as u64,
                            source: "user".to_owned(),
                            message: Some(prompt_text),
                            model_name: None,
                            reasoning_content: None,
                            tool_calls: Vec::new(),
                            observation: None,
                            metrics: None,
                            extra: Some(extra),
                        });
                    }
                }
            }
            TraceEvent::Transition {
                event,
                from,
                to,
                actions,
                status,
                output,
                error,
                ..
            } => {
                if rec.machine_path.is_none() {
                    final_states = to.clone();
                    final_status = Some(status.clone());
                    if !output.is_null() {
                        final_output = Some(output.clone());
                    }
                    if error.is_some() {
                        final_error = error.clone();
                    }
                }

                let mut tr_entry = json!({
                    "seq": rec.seq,
                    "t_ms": rec.t_ms,
                    "machine": rec.machine,
                    "event": event.event_type,
                    "from": from,
                    "to": to,
                    "actions": actions,
                });
                if let Some(path) = &rec.machine_path {
                    tr_entry["machine_path"] = json!(path);
                }
                if let Some(pid) = &rec.parent_invoke_id {
                    tr_entry["parent_invoke_id"] = json!(pid);
                }
                transitions_log.push(tr_entry);

                // Record external user events (e.g. PROMPT) as user steps.
                if event.origin == Value::String("external".to_owned()) {
                    let msg = extract_event_message(&event.event_type, &event.payload);
                    let mut extra = Map::new();
                    extra.insert("starness_event".to_owned(), json!(event.event_type));
                    extra.insert("starness_from".to_owned(), json!(from));
                    extra.insert("starness_to".to_owned(), json!(to));
                    extra.insert("t_ms".to_owned(), json!(rec.t_ms));
                    steps.push(AtifStep {
                        step_id: (steps.len() + 1) as u64,
                        source: "user".to_owned(),
                        message: Some(msg),
                        model_name: None,
                        reasoning_content: None,
                        tool_calls: Vec::new(),
                        observation: None,
                        metrics: None,
                        extra: Some(extra),
                    });
                }
            }
            TraceEvent::ServiceStarted {
                invoke_id,
                state,
                src,
                input,
            } => {
                in_flight.insert(
                    (rec.machine_path.clone(), invoke_id.clone()),
                    InFlightService {
                        state: state.clone(),
                        src: src.clone(),
                        started_t_ms: rec.t_ms,
                        input: input.clone(),
                        ..Default::default()
                    },
                );
            }
            TraceEvent::ServiceProgress {
                invoke_id,
                stream,
                chunk,
                ..
            } => {
                if let Some(svc) =
                    in_flight.get_mut(&(rec.machine_path.clone(), invoke_id.clone()))
                {
                    match stream {
                        ProgressKind::AgentText => svc.agent_text.push_str(chunk),
                        ProgressKind::AgentThought => svc.agent_thought.push_str(chunk),
                        ProgressKind::Stdout => {
                            if !svc.stdout.is_empty() {
                                svc.stdout.push('\n');
                            }
                            svc.stdout.push_str(chunk);
                        }
                        ProgressKind::Stderr => {
                            if !svc.stderr.is_empty() {
                                svc.stderr.push('\n');
                            }
                            svc.stderr.push_str(chunk);
                        }
                        ProgressKind::ToolCall
                        | ProgressKind::Plan
                        | ProgressKind::Artifact
                        | ProgressKind::Http
                        | ProgressKind::Log => {
                            svc.logs.push(chunk.clone());
                        }
                    }
                }
            }
            TraceEvent::UsageRecorded {
                invoke_id,
                model,
                tokens,
                metered_cost_usd,
                equivalent_cost_usd,
                ..
            } => {
                if first_model.is_none() && !model.is_empty() {
                    first_model = Some(model.clone());
                }
                let cost = metered_cost_usd.or(*equivalent_cost_usd);
                let cached = tokens.cache_read_tokens.unwrap_or(0);
                total_prompt_tokens = total_prompt_tokens.saturating_add(tokens.input_tokens);
                total_completion_tokens =
                    total_completion_tokens.saturating_add(tokens.output_tokens);
                total_cached_tokens = total_cached_tokens.saturating_add(cached);
                if let Some(c) = cost {
                    total_cost_usd += c;
                }

                if let Some(svc) =
                    in_flight.get_mut(&(rec.machine_path.clone(), invoke_id.clone()))
                {
                    svc.model_name = Some(model.clone());
                    let entry = svc.metrics.get_or_insert_with(AtifStepMetrics::default);
                    entry.prompt_tokens =
                        Some(entry.prompt_tokens.unwrap_or(0) + tokens.input_tokens);
                    entry.completion_tokens =
                        Some(entry.completion_tokens.unwrap_or(0) + tokens.output_tokens);
                    if cached > 0 {
                        entry.cached_tokens = Some(entry.cached_tokens.unwrap_or(0) + cached);
                    }
                    if let Some(c) = cost {
                        entry.cost_usd = Some(entry.cost_usd.unwrap_or(0.0) + c);
                    }
                }
            }
            TraceEvent::ServiceFinished {
                invoke_id,
                state,
                src,
                ok,
                output,
                error,
                duration_ms,
            } => {
                let svc = in_flight
                    .remove(&(rec.machine_path.clone(), invoke_id.clone()))
                    .unwrap_or_else(|| InFlightService {
                        state: state.clone(),
                        src: src.clone(),
                        started_t_ms: rec.t_ms.saturating_sub(*duration_ms),
                        ..Default::default()
                    });

                let mut step = build_service_step(
                    (steps.len() + 1) as u64,
                    invoke_id,
                    svc,
                    *ok,
                    output.as_ref(),
                    error.as_deref(),
                    *duration_ms,
                );
                if rec.machine_path.is_some() || rec.parent_invoke_id.is_some() {
                    let extra = step.extra.get_or_insert_with(Map::new);
                    extra.insert("starness_machine".to_owned(), json!(rec.machine));
                    if let Some(path) = &rec.machine_path {
                        extra.insert("starness_machine_path".to_owned(), json!(path));
                    }
                    if let Some(pid) = &rec.parent_invoke_id {
                        extra.insert("starness_parent_invoke_id".to_owned(), json!(pid));
                    }
                }
                steps.push(step);
            }
            TraceEvent::Error { message } => {
                if rec.machine_path.is_none() {
                    final_error = Some(message.clone());
                }
            }
            TraceEvent::Stopped { states, status } => {
                if rec.machine_path.is_none() {
                    final_states = states.clone();
                    final_status = Some(status.clone());
                }
            }
            TraceEvent::EventDropped { .. } | TraceEvent::EventEmitted { .. } => {}
        }
    }

    // Prefer UsageReport totals when supplied (includes nested subcharts/overrides).
    let final_metrics = if let Some(report) = usage_report {
        AtifFinalMetrics {
            total_prompt_tokens: report.totals.tokens.input_tokens,
            total_completion_tokens: report.totals.tokens.output_tokens,
            total_cached_tokens: report.totals.tokens.cache_read_tokens.unwrap_or(0),
            total_cost_usd: report.totals.metered_cost_usd,
            total_steps: steps.len() as u64,
        }
    } else {
        AtifFinalMetrics {
            total_prompt_tokens,
            total_completion_tokens,
            total_cached_tokens,
            total_cost_usd,
            total_steps: steps.len() as u64,
        }
    };

    let mut agent_extra = meta.agent_extra.clone();
    agent_extra.insert("machine_id".to_owned(), json!(machine_id));

    let mut root_extra = Map::new();
    root_extra.insert("starness_final_states".to_owned(), json!(final_states));
    if let Some(status) = final_status {
        root_extra.insert("starness_status".to_owned(), json!(status));
    }
    if let Some(out) = final_output {
        root_extra.insert("starness_output".to_owned(), out);
    }
    if let Some(err) = final_error {
        root_extra.insert("starness_error".to_owned(), json!(err));
    }
    if !transitions_log.is_empty() {
        root_extra.insert("starness_transitions".to_owned(), Value::Array(transitions_log));
    }

    AtifTrajectory {
        schema_version: ATIF_SCHEMA_VERSION.to_owned(),
        session_id,
        agent: AtifAgent {
            name: "starness".to_owned(),
            version: meta
                .agent_version
                .clone()
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned()),
            model_name: first_model.or_else(|| meta.default_model.clone()),
            extra: Some(agent_extra),
        },
        steps,
        notes: meta.notes.clone(),
        final_metrics,
        extra: Some(root_extra),
    }
}

fn build_service_step(
    step_id: u64,
    invoke_id: &str,
    svc: InFlightService,
    ok: bool,
    output: Option<&Value>,
    error: Option<&str>,
    duration_ms: u64,
) -> AtifStep {
    let mut extra = Map::new();
    extra.insert("starness_state".to_owned(), json!(svc.state));
    extra.insert("starness_src".to_owned(), json!(svc.src));
    extra.insert("starness_invoke_id".to_owned(), json!(invoke_id));
    extra.insert("starness_ok".to_owned(), json!(ok));
    extra.insert("duration_ms".to_owned(), json!(duration_ms));
    extra.insert("started_t_ms".to_owned(), json!(svc.started_t_ms));
    if let Some(err) = error {
        extra.insert("error".to_owned(), json!(err));
    }

    let is_tool_like = matches!(
        BuiltinService::from_service_name(&svc.src),
        Some(
            BuiltinService::Exec
                | BuiltinService::Mcp
                | BuiltinService::Http
                | BuiltinService::Batch
        )
    ) || matches!(
        svc.src.as_str(),
        "__starness_exec__" | "__starness_mcp__" | "__starness_http__" | "__starness_batch__"
    );

    if is_tool_like {
        let call_id = invoke_id.to_owned();
        let fn_name = extract_tool_name(&svc.src, &svc.input);
        let tool_calls = vec![AtifToolCall {
            tool_call_id: call_id.clone(),
            function_name: fn_name,
            arguments: svc.input,
        }];
        let content = if let Some(err) = error {
            format!("ERROR: {err}")
        } else if !svc.stdout.is_empty() || !svc.stderr.is_empty() {
            match (svc.stdout.is_empty(), svc.stderr.is_empty()) {
                (false, true) => svc.stdout,
                (true, false) => format!("stderr:\n{}", svc.stderr),
                (false, false) => format!("{}\nstderr:\n{}", svc.stdout, svc.stderr),
                (true, true) => String::new(),
            }
        } else if let Some(out) = output {
            serde_json::to_string(out).unwrap_or_default()
        } else {
            String::new()
        };

        return AtifStep {
            step_id,
            source: "agent".to_owned(),
            message: None,
            model_name: svc.model_name,
            reasoning_content: None,
            tool_calls,
            observation: Some(AtifObservation {
                results: vec![AtifObservationResult {
                    source_call_id: Some(call_id),
                    content,
                }],
            }),
            metrics: svc.metrics,
            extra: Some(extra),
        };
    }

    // LLM / Decide / ACP / custom agent step.
    let mut tool_calls = Vec::new();
    let mut message = if !svc.agent_text.is_empty() {
        Some(svc.agent_text)
    } else {
        None
    };
    let mut reasoning_content = if !svc.agent_thought.is_empty() {
        Some(svc.agent_thought)
    } else {
        None
    };

    if let Some(out) = output {
        if message.is_none()
            && let Some(text) = out.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            message = Some(text.to_owned());
        }
        if reasoning_content.is_none()
            && let Some(thought) = out.get("reasoning").and_then(Value::as_str)
            && !thought.is_empty()
        {
            reasoning_content = Some(thought.to_owned());
        }
        if let Some(calls) = out.get("tool_calls").and_then(Value::as_array) {
            for (idx, call) in calls.iter().enumerate() {
                let id = call
                    .get("call_id")
                    .or_else(|| call.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("{invoke_id}_call_{idx}"));
                let name = call
                    .get("fn_name")
                    .or_else(|| call.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let args = call
                    .get("fn_arguments")
                    .or_else(|| call.get("args"))
                    .cloned()
                    .unwrap_or(Value::Null);
                tool_calls.push(AtifToolCall {
                    tool_call_id: id,
                    function_name: name,
                    arguments: args,
                });
            }
        }
        // Fallback message for structured/decide outputs when no plain text exists.
        if message.is_none() && tool_calls.is_empty() {
            if let Some(structured) = out.get("structured").filter(|v| !v.is_null()) {
                message = serde_json::to_string(structured).ok();
            } else if let Some(answers) = out.get("answers").filter(|v| !v.is_null()) {
                message = serde_json::to_string(answers).ok();
            }
        }
    }

    if message.is_none()
        && let Some(err) = error
    {
        message = Some(format!("ERROR: {err}"));
    }

    AtifStep {
        step_id,
        source: "agent".to_owned(),
        message,
        model_name: svc.model_name,
        reasoning_content,
        tool_calls,
        observation: None,
        metrics: svc.metrics,
        extra: Some(extra),
    }
}

fn extract_initial_prompt(context: &Value) -> Option<String> {
    let obj = context.as_object()?;
    for key in ["instruction", "prompt", "task", "ticket", "query", "input"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some(s.to_owned());
        }
    }
    None
}

fn extract_event_message(event_type: &str, payload: &Value) -> String {
    if let Some(obj) = payload.as_object() {
        for key in ["text", "prompt", "message", "instruction", "input"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                return s.to_owned();
            }
        }
    }
    if payload.is_null() {
        event_type.to_owned()
    } else {
        format!("{event_type}: {}", serde_json::to_string(payload).unwrap_or_default())
    }
}

fn extract_tool_name(src: &str, input: &Value) -> String {
    let builtin = BuiltinService::from_service_name(src).or(match src {
        "__starness_exec__" => Some(BuiltinService::Exec),
        "__starness_mcp__" => Some(BuiltinService::Mcp),
        "__starness_http__" => Some(BuiltinService::Http),
        "__starness_batch__" => Some(BuiltinService::Batch),
        _ => None,
    });
    match builtin {
        Some(BuiltinService::Exec) => input
            .get("cmd")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .map(|bin| format!("exec:{bin}"))
            .unwrap_or_else(|| "exec".to_owned()),
        Some(BuiltinService::Mcp) => {
            let tool = input.get("tool").and_then(Value::as_str).unwrap_or("call");
            format!("mcp:{tool}")
        }
        Some(BuiltinService::Http) => {
            let method = input.get("method").and_then(Value::as_str).unwrap_or("GET");
            format!("http:{method}")
        }
        Some(BuiltinService::Batch) => "invoke_all".to_owned(),
        _ => src.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use starness_ir::{CostSource, ResolvedBilling, TokenUsage, UsageTotals};

    use super::*;
    use crate::trace::TraceEventInfo;

    fn mk_rec(seq: u64, t_ms: u64, event: TraceEvent) -> TraceRecord {
        TraceRecord {
            seq,
            t_ms,
            machine: "coding_harness".to_owned(),
            instance_id: None,
            parent_invoke_id: None,
            machine_path: None,
            event,
        }
    }

    #[test]
    fn exports_llm_and_exec_steps_into_valid_atif() {
        let records = vec![
            mk_rec(
                1,
                0,
                TraceEvent::Started {
                    states: vec!["thinking".to_owned()],
                    actions: vec![],
                    context: json!({"instruction": "Fix the bug in main.rs"}),
                    status: "running".to_owned(),
                },
            ),
            mk_rec(
                2,
                5,
                TraceEvent::ServiceStarted {
                    invoke_id: "inv_llm_1".to_owned(),
                    state: "thinking".to_owned(),
                    src: "__starness_llm__".to_owned(),
                    input: json!({"model": "claude-haiku-5-5"}),
                },
            ),
            mk_rec(
                3,
                10,
                TraceEvent::ServiceProgress {
                    invoke_id: "inv_llm_1".to_owned(),
                    state: "thinking".to_owned(),
                    src: "__starness_llm__".to_owned(),
                    stream: ProgressKind::AgentThought,
                    chunk: "Let me inspect main.rs.".to_owned(),
                },
            ),
            mk_rec(
                4,
                20,
                TraceEvent::UsageRecorded {
                    invoke_id: "inv_llm_1".to_owned(),
                    state: "thinking".to_owned(),
                    src: "__starness_llm__".to_owned(),
                    provider: "anthropic".to_owned(),
                    model: "claude-haiku-5-5".to_owned(),
                    billing: ResolvedBilling::Api,
                    tokens: TokenUsage {
                        input_tokens: 100,
                        output_tokens: 40,
                        total_tokens: 140,
                        cache_read_tokens: Some(25),
                        cache_write_tokens: None,
                        reasoning_tokens: None,
                    },
                    metered_cost_usd: Some(0.0012),
                    equivalent_cost_usd: None,
                    cost_source: CostSource::Catalog,
                    totals: UsageTotals::default(),
                },
            ),
            mk_rec(
                5,
                25,
                TraceEvent::ServiceFinished {
                    invoke_id: "inv_llm_1".to_owned(),
                    state: "thinking".to_owned(),
                    src: "__starness_llm__".to_owned(),
                    ok: true,
                    output: Some(json!({
                        "text": "Running cargo test.",
                        "tool_calls": [
                            {"call_id": "tc_1", "fn_name": "bash", "fn_arguments": {"cmd": "cargo test"}}
                        ]
                    })),
                    error: None,
                    duration_ms: 20,
                },
            ),
            mk_rec(
                6,
                30,
                TraceEvent::ServiceStarted {
                    invoke_id: "inv_exec_1".to_owned(),
                    state: "acting".to_owned(),
                    src: BuiltinService::Exec.service_name().to_owned(),
                    input: json!({"cmd": ["cargo", "test"]}),
                },
            ),
            mk_rec(
                7,
                40,
                TraceEvent::ServiceProgress {
                    invoke_id: "inv_exec_1".to_owned(),
                    state: "acting".to_owned(),
                    src: BuiltinService::Exec.service_name().to_owned(),
                    stream: ProgressKind::Stdout,
                    chunk: "test result: ok. 5 passed".to_owned(),
                },
            ),
            mk_rec(
                8,
                45,
                TraceEvent::ServiceFinished {
                    invoke_id: "inv_exec_1".to_owned(),
                    state: "acting".to_owned(),
                    src: BuiltinService::Exec.service_name().to_owned(),
                    ok: true,
                    output: Some(json!({"exit_code": 0})),
                    error: None,
                    duration_ms: 15,
                },
            ),
            mk_rec(
                9,
                50,
                TraceEvent::Transition {
                    event: TraceEventInfo {
                        event_type: "starness.done.actor.inv_exec_1".to_owned(),
                        payload: json!({}),
                        origin: json!("done_actor"),
                    },
                    from: vec!["acting".to_owned()],
                    to: vec!["done".to_owned()],
                    actions: vec![],
                    changed: true,
                    unhandled: false,
                    context: json!({}),
                    status: "done".to_owned(),
                    output: json!({"status": "ok"}),
                    error: None,
                },
            ),
        ];

        let atif = trace_records_to_atif(&records, None, &AtifExportMeta::default());
        assert_eq!(atif.schema_version, ATIF_SCHEMA_VERSION);
        assert_eq!(atif.agent.name, "starness");
        assert_eq!(atif.agent.model_name.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(atif.steps.len(), 3);

        assert_eq!(atif.steps[0].source, "user");
        assert_eq!(
            atif.steps[0].message.as_deref(),
            Some("Fix the bug in main.rs")
        );

        assert_eq!(atif.steps[1].source, "agent");
        assert_eq!(
            atif.steps[1].reasoning_content.as_deref(),
            Some("Let me inspect main.rs.")
        );
        assert_eq!(atif.steps[1].tool_calls.len(), 1);
        assert_eq!(atif.steps[1].tool_calls[0].tool_call_id, "tc_1");
        assert_eq!(atif.steps[1].metrics.as_ref().unwrap().prompt_tokens, Some(100));

        assert_eq!(atif.steps[2].tool_calls[0].function_name, "exec:cargo");
        assert_eq!(
            atif.steps[2].observation.as_ref().unwrap().results[0].content,
            "test result: ok. 5 passed"
        );

        assert_eq!(atif.final_metrics.total_prompt_tokens, 100);
        assert_eq!(atif.final_metrics.total_completion_tokens, 40);
        assert_eq!(atif.final_metrics.total_cached_tokens, 25);
        assert!((atif.final_metrics.total_cost_usd - 0.0012).abs() < 1e-9);
        assert_eq!(atif.final_metrics.total_steps, 3);
    }
}
