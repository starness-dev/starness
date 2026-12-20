//! Typed dispatch trait for built-in `@starness/*` effect services.

use std::future::Future;
use std::pin::Pin;

use serde_json::Value;
use starness_ir::BuiltinService;

use crate::builtins;
use crate::exec_ctx::ExecCtx;

/// Boxed future returned by [`EffectDriver::execute_async`].
pub type EffectFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send + 'a>>;

/// Typed driver executing all built-in `@starness/*` services with an explicit [`ExecCtx`].
pub trait EffectDriver: Send + Sync + 'static {
    /// Executes `service` synchronously when supported (used by [`crate::StarnessSyncRunner`]).
    /// Returning `None` indicates this driver is async-only and requires [`crate::StarnessActor`].
    fn execute_sync(
        &self,
        _service: BuiltinService,
        _exec: &ExecCtx,
        _ctx: &Value,
        _input: &Value,
    ) -> Option<anyhow::Result<Value>> {
        None
    }

    /// Executes `service` asynchronously with explicit capability context `exec`.
    fn execute_async<'a>(
        &'a self,
        service: BuiltinService,
        exec: ExecCtx,
        ctx: Value,
        input: Value,
    ) -> EffectFuture<'a>;
}

/// Default production driver dispatching built-in effects to `crate::builtins::*`.
#[derive(Debug, Default, Clone, Copy)]
pub struct BuiltinEffectDriver;

impl EffectDriver for BuiltinEffectDriver {
    fn execute_sync(
        &self,
        service: BuiltinService,
        exec: &ExecCtx,
        ctx: &Value,
        input: &Value,
    ) -> Option<anyhow::Result<Value>> {
        match service {
            BuiltinService::Clock => Some(builtins::clock::execute_clock(exec, ctx, input)),
            _ => None,
        }
    }

    fn execute_async<'a>(
        &'a self,
        service: BuiltinService,
        exec: ExecCtx,
        ctx: Value,
        input: Value,
    ) -> EffectFuture<'a> {
        Box::pin(async move {
            match service {
                BuiltinService::Http => builtins::http::execute_http_request(&exec, ctx, input).await,
                BuiltinService::Exec => builtins::exec::execute_command(&exec, ctx, input).await,
                BuiltinService::Acp => builtins::acp::execute_acp_turn(&exec, ctx, input).await,
                BuiltinService::Mcp => {
                    builtins::mcp::execute_mcp_client_call(&exec, ctx, input).await
                }
                BuiltinService::Decide => builtins::decide::execute_decision(&exec, ctx, input).await,
                BuiltinService::Llm => builtins::llm::execute_llm(&exec, ctx, input).await,
                BuiltinService::Batch => builtins::batch::execute_batch(&exec, ctx, input).await,
                BuiltinService::Statechart => {
                    builtins::statechart::execute_statechart(&exec, ctx, input).await
                }
                BuiltinService::Clock => builtins::clock::execute_clock(&exec, &ctx, &input),
            }
        })
    }
}
