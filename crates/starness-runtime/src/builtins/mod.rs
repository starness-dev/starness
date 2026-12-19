//! Built-in `@starness/*` runtime drivers (`http`, `exec`, `acp`, `mcp`, `decide`, `llm`, `batch`, `secrets`).

pub mod acp;
pub mod batch;
pub mod decide;
pub mod exec;
pub mod http;
pub mod llm;
pub mod mcp;
pub mod secrets;
pub mod statechart;

use serde_json::Value;
use starness_starlark::{
    BUILTIN_ACP_SERVICE, BUILTIN_BATCH_SERVICE, BUILTIN_DECIDE_SERVICE, BUILTIN_EXEC_SERVICE,
    BUILTIN_HTTP_SERVICE, BUILTIN_LLM_SERVICE, BUILTIN_MCP_SERVICE, BUILTIN_STATECHART_SERVICE,
};

use crate::HostCallbacks;

/// Formats an optional `context = ...` value (`True`, string, or JSON value) into `<context>...</context>`.
pub(crate) fn render_state_context_block(
    machine_ctx: &Value,
    explicit_ctx: Option<&Value>,
) -> Option<String> {
    let target = match explicit_ctx {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return None,
        Some(Value::Bool(true)) => machine_ctx,
        Some(other) => other,
    };
    let body = match target {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    };
    Some(format!("<context>\n{body}\n</context>"))
}

/// Registers all built-in `@starness/*` async drivers (`http`, `exec`, `acp`, `mcp`, `decide`, `llm`, `batch`) onto `callbacks`.
pub fn register_builtin_drivers(callbacks: HostCallbacks) -> HostCallbacks {
    callbacks
        .on_async_service(BUILTIN_HTTP_SERVICE, http::execute_http_request)
        .on_async_service(BUILTIN_EXEC_SERVICE, exec::execute_command)
        .on_async_service(BUILTIN_ACP_SERVICE, acp::execute_acp_turn)
        .on_async_service(BUILTIN_MCP_SERVICE, mcp::execute_mcp_client_call)
        .on_async_service(BUILTIN_DECIDE_SERVICE, decide::execute_decision)
        .on_async_service(BUILTIN_LLM_SERVICE, llm::execute_llm)
        .on_async_service(BUILTIN_BATCH_SERVICE, batch::execute_batch)
        .on_async_service(BUILTIN_STATECHART_SERVICE, statechart::execute_statechart)
}
