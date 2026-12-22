//! Built-in `@starness/*` runtime drivers (`http`, `exec`, `acp`, `mcp`, `decide`, `llm`, `batch`, `clock`, `secrets`).

pub mod acp;
pub mod batch;
pub mod child_isolation;
pub mod clock;
pub mod decide;
pub mod exec;
pub mod gateway_proxy;
pub mod http;
pub mod llm;
pub mod mcp;
pub mod secrets;
pub mod statechart;

use serde_json::Value;

use crate::HostCallbacks;
use crate::driver::BuiltinEffectDriver;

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

/// Attaches the default [`BuiltinEffectDriver`] for all built-in `@starness/*` services onto `callbacks`.
pub fn register_builtin_drivers(callbacks: HostCallbacks) -> HostCallbacks {
    callbacks.with_effect_driver(BuiltinEffectDriver)
}
