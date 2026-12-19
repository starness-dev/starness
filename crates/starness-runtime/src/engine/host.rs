use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use starness_ir::{CallableId, EffectSpec, SendTarget};
use starness_starlark::{CompiledCallable, CompiledChart};

use super::actor::{ActorMailbox, ChildMailboxEntry, ChildMailboxMap};
use super::step::EngineHost;
use super::types::{EngineEvent, EventOrigin};
use crate::exec_ctx::{ExecCtx, InvokeMeta, StateChartRuntimeScope, ToolRuntimeScope};
use crate::trace::TraceHub;
use crate::{
    ChartEvent, ChartRuntimeError, HostCallbacks, eval_starlark_delay,
    eval_starlark_emit_payload, eval_starlark_guard, eval_starlark_reducer, eval_value_expr,
};

/// Bridges [`EngineHost`] and invoke execution to frozen Starlark callables,
/// Rust [`HostCallbacks`], and [`TraceHub`].
#[derive(Clone)]
pub struct ChartEngineHost {
    pub chart: Arc<CompiledChart>,
    pub callbacks: HostCallbacks,
    pub trace: Option<Arc<TraceHub>>,
    pub nesting_depth: u32,
    callables: Arc<Vec<CompiledCallable>>,
    type_registry: Arc<starness_starlark::TypeRegistry>,
    tool_slots: Arc<Vec<starness_starlark::CompiledAgentTool>>,
    child_charts: Arc<Vec<Option<Arc<CompiledChart>>>>,
    child_charts_by_id: Arc<HashMap<String, Arc<CompiledChart>>>,
    callbacks_for_children: Arc<HostCallbacks>,
    declared_actions: Arc<HashSet<String>>,
    parent_mailbox: Option<ActorMailbox>,
    self_mailbox: Option<ActorMailbox>,
    child_mailboxes: ChildMailboxMap,
}

impl ChartEngineHost {
    pub fn new(
        chart: Arc<CompiledChart>,
        callbacks: HostCallbacks,
        trace: Option<Arc<TraceHub>>,
        nesting_depth: u32,
    ) -> Self {
        let mut declared_actions = HashSet::new();
        crate::collect_declared_named_actions(&chart.ir.states, &mut declared_actions);
        let callables = Arc::new(chart.callables.clone());
        let type_registry = Arc::new(chart.type_registry.clone());
        let tool_slots = Arc::new(chart.tools.clone());
        let child_charts = Arc::new(chart.child_charts.clone());
        let child_charts_by_id = Arc::new(chart.child_charts_by_id.clone());
        let callbacks_for_children = Arc::new(callbacks.clone());
        Self {
            chart,
            callbacks,
            trace,
            nesting_depth,
            callables,
            type_registry,
            tool_slots,
            child_charts,
            child_charts_by_id,
            callbacks_for_children,
            declared_actions: Arc::new(declared_actions),
            parent_mailbox: None,
            self_mailbox: None,
            child_mailboxes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_parent_mailbox(mut self, parent: Option<ActorMailbox>) -> Self {
        self.parent_mailbox = parent;
        self
    }

    pub fn set_self_mailbox(&mut self, mailbox: ActorMailbox) {
        self.self_mailbox = Some(mailbox);
    }

    pub fn child_mailboxes(&self) -> &ChildMailboxMap {
        &self.child_mailboxes
    }

    pub fn resolve_invoke_input(
        &self,
        service_name: &str,
        effect: &EffectSpec,
        ctx: &Value,
    ) -> Result<Value, ChartRuntimeError> {
        eval_value_expr(
            service_name,
            &effect.to_input_expr(),
            &self.callables,
            self.chart.context_record_type.as_ref(),
            &self.type_registry,
            ctx,
        )
    }

    fn make_exec_ctx(
        &self,
        meta: InvokeMeta,
        ctx_snapshot: &Value,
        auto_forward: bool,
    ) -> ExecCtx {
        let tools = (!self.tool_slots.is_empty()).then(|| ToolRuntimeScope {
            tools: Arc::clone(&self.tool_slots),
            type_registry: Arc::clone(&self.type_registry),
            context_record_type: self.chart.context_record_type.clone(),
            ctx_snapshot: ctx_snapshot.clone(),
        });
        let invoke_id = meta.invoke_id.clone();
        let statecharts = (!self.child_charts.is_empty() || !self.child_charts_by_id.is_empty())
            .then(|| StateChartRuntimeScope {
                child_charts: Arc::clone(&self.child_charts),
                child_charts_by_id: Arc::clone(&self.child_charts_by_id),
                callbacks: Arc::clone(&self.callbacks_for_children),
                nesting_depth: self.nesting_depth,
                parent_mailbox: self.self_mailbox.clone(),
                parent_children: Arc::clone(&self.child_mailboxes),
                invoke_id,
                auto_forward,
            });
        ExecCtx::new(self.trace.as_ref().map(Arc::clone), Some(meta))
            .with_tools(tools)
            .with_statecharts(statecharts)
    }

    pub fn run_sync_invoke(
        &self,
        spec: &super::types::InvokeSpec,
    ) -> Result<Value, anyhow::Error> {
        let meta = InvokeMeta {
            invoke_id: spec.invoke_id.clone(),
            state: spec.state_key.clone(),
            src: spec.service_name.clone(),
            ordinal: spec.ordinal,
        };
        let exec = self.make_exec_ctx(meta, &spec.context_snapshot, spec.auto_forward);
        let started = std::time::Instant::now();
        let builtin = spec.effect.builtin_service();

        let result = (|| -> Result<Value, anyhow::Error> {
            let resolved_input = self
                .resolve_invoke_input(&spec.service_name, &spec.effect, &spec.context_snapshot)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            exec.started(&resolved_input);
            if let Some(service_fn) = self.callbacks.sync_services.get(&spec.service_name) {
                return service_fn(&exec, &spec.context_snapshot, &resolved_input)
                    .map_err(|e| e.context(format!("service `{}`", spec.service_name)));
            }
            if let Some(builtin_svc) = builtin
                && let Some(driver) = &self.callbacks.effect_driver
            {
                if let Some(res) =
                    driver.execute_sync(builtin_svc, &exec, &spec.context_snapshot, &resolved_input)
                {
                    return res.map_err(|e| e.context(format!("service `{}`", spec.service_name)));
                }
                anyhow::bail!(
                    "service `{}` is async-only and requires `StarnessActor`",
                    spec.service_name
                );
            }
            if let Some(child_chart) = self.callbacks.child_machines.get(&spec.service_name) {
                let mut child_run = (**child_chart).clone();
                if !resolved_input.is_null() {
                    crate::merge_context_patch(&mut child_run.ir.context, resolved_input)?;
                }
                let child_runner = crate::StarnessSyncRunner::start(
                    &child_run,
                    self.callbacks.clone().without_budget_override(),
                )
                .map_err(|e| anyhow::anyhow!("child machine `{}`: {e}", spec.service_name))?;
                return child_runner
                    .resolved_output()
                    .map_err(|e| anyhow::anyhow!("child machine `{}`: {e}", spec.service_name));
            }
            if self.callbacks.async_services.contains_key(&spec.service_name) {
                anyhow::bail!(
                    "service `{}` is async-only and requires `StarnessActor`",
                    spec.service_name
                );
            }
            anyhow::bail!("missing service `{}`", spec.service_name)
        })();

        let result = exec.scrub_outcome(result);
        exec.finished(result.as_ref().map_err(|e| format!("{e:#}")), started);
        result
    }

    pub async fn run_async_invoke(
        &self,
        spec: super::types::InvokeSpec,
    ) -> Result<Value, anyhow::Error> {
        let meta = InvokeMeta {
            invoke_id: spec.invoke_id.clone(),
            state: spec.state_key.clone(),
            src: spec.service_name.clone(),
            ordinal: spec.ordinal,
        };
        let exec = self.make_exec_ctx(meta, &spec.context_snapshot, spec.auto_forward);
        let resolved_input = self
            .resolve_invoke_input(&spec.service_name, &spec.effect, &spec.context_snapshot)
            .map_err(|e| anyhow::anyhow!("{e}"));
        let started = std::time::Instant::now();

        let service_name = spec.service_name.clone();
        let builtin = spec.effect.builtin_service();
        let ctx = spec.context_snapshot;
        let async_svc = self.callbacks.async_services.get(&service_name).cloned();
        let sync_svc = self.callbacks.sync_services.get(&service_name).cloned();
        let effect_driver = self.callbacks.effect_driver.clone();
        let child_chart = self.callbacks.child_machines.get(&service_name).cloned();
        let child_callbacks = self.callbacks.clone().without_budget_override();
        let parent_mailbox_for_child = self.self_mailbox.clone();
        let child_mailboxes_for_child = Arc::clone(&self.child_mailboxes);
        let invoke_id_for_child = spec.invoke_id.clone();
        let auto_forward_for_child = spec.auto_forward;
        let child_nesting_depth = self.nesting_depth + 1;

        let res = async {
            let resolved_input = resolved_input?;
            exec.started(&resolved_input);
            if let Some(handler) = async_svc {
                handler(exec.clone(), ctx, resolved_input).await
            } else if let Some(handler) = sync_svc {
                handler(&exec, &ctx, &resolved_input)
            } else if let Some(builtin_svc) = builtin
                && let Some(driver) = effect_driver
            {
                driver
                    .execute_async(builtin_svc, exec.clone(), ctx, resolved_input)
                    .await
            } else if let Some(child) = child_chart {
                let mut child_run = (*child).clone();
                if !resolved_input.is_null() {
                    crate::merge_context_patch(&mut child_run.ir.context, resolved_input)?;
                }
                let actor = crate::StarnessActor::spawn_with_parent_and_depth(
                    &child_run,
                    child_callbacks,
                    None,
                    child_nesting_depth,
                    parent_mailbox_for_child,
                )
                .map_err(|e| anyhow::anyhow!("child machine `{service_name}`: {e}"))?;
                if let Ok(mut map) = child_mailboxes_for_child.lock() {
                    map.insert(
                        invoke_id_for_child.clone(),
                        ChildMailboxEntry {
                            mailbox: actor.mailbox(),
                            auto_forward: auto_forward_for_child,
                        },
                    );
                }
                let wait_res = actor
                    .wait_done()
                    .await
                    .map_err(|e| anyhow::anyhow!("child machine `{service_name}`: {e}"));
                if let Ok(mut map) = child_mailboxes_for_child.lock() {
                    map.remove(&invoke_id_for_child);
                }
                wait_res?;
                let out = actor
                    .resolved_output()
                    .await
                    .map_err(|e| anyhow::anyhow!("child machine `{service_name}`: {e}"))?;
                actor.stop().await;
                Ok(out)
            } else {
                anyhow::bail!("missing service `{service_name}`")
            }
        }
        .await
        .map_err(|e| e.context(format!("service `{service_name}`")));

        let res = exec.scrub_outcome(res);
        exec.finished(res.as_ref().map_err(|e| format!("{e:#}")), started);
        res
    }
}

fn event_to_chart_event(event: &EngineEvent) -> ChartEvent {
    ChartEvent {
        event_type: event.event_type().to_owned(),
        payload: event.payload().into_owned(),
    }
}

fn event_to_json(event: &EngineEvent) -> Value {
    let mut obj = match event.payload().as_ref() {
        Value::Object(map) => map.clone(),
        Value::Null => Map::new(),
        other => {
            let mut m = Map::new();
            m.insert("payload".to_owned(), other.clone());
            m
        }
    };
    obj.entry("type".to_owned())
        .or_insert_with(|| Value::String(event.event_type().to_owned()));
    Value::Object(obj)
}

impl EngineHost for ChartEngineHost {
    fn eval_guard_named(
        &self,
        name: &str,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError> {
        let Some(handler) = self.callbacks.guards.get(name) else {
            return Err(ChartRuntimeError::Execution(format!(
                "missing guard `{name}`"
            )));
        };
        let ce = event_to_chart_event(event);
        handler(ctx, &ce).map_err(|e| ChartRuntimeError::Execution(format!("guard `{name}`: {e:#}")))
    }

    fn eval_guard_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<bool, ChartRuntimeError> {
        let Some(entry) = self.chart.callable(slot) else {
            return Err(ChartRuntimeError::Execution(format!(
                "missing frozen guard callable `{slot}`"
            )));
        };
        let ev_json = event_to_json(event);
        eval_starlark_guard(
            &entry.name,
            &entry.func,
            self.chart.context_record_type.as_ref(),
            &self.type_registry,
            ctx,
            event.event_type(),
            &ev_json,
        )
    }

    fn eval_assign_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError> {
        let Some(entry) = self.chart.callable(slot) else {
            return Err(ChartRuntimeError::Execution(format!(
                "missing frozen reducer callable `{slot}`"
            )));
        };
        let ev_json = event_to_json(event);
        eval_starlark_reducer(
            &entry.name,
            &entry.func,
            self.chart.context_record_type.as_ref(),
            &self.type_registry,
            ctx,
            event.event_type(),
            &ev_json,
        )
    }

    fn eval_action_named(
        &self,
        name: &str,
        ctx: &mut Value,
        event: &EngineEvent,
    ) -> Result<(), ChartRuntimeError> {
        if let Some(handler) = self.callbacks.actions.get(name) {
            let ce = event_to_chart_event(event);
            return handler(ctx, &ce)
                .map_err(|e| ChartRuntimeError::Execution(format!("action `{name}`: {e:#}")));
        }
        if !self.callbacks.strict_actions && self.declared_actions.contains(name) {
            return Ok(());
        }
        Err(ChartRuntimeError::Execution(format!(
            "missing action `{name}`"
        )))
    }

    fn eval_emit_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<Value, ChartRuntimeError> {
        let Some(callable) = self.callables.get(slot.0) else {
            return Err(ChartRuntimeError::Execution(format!(
                "missing emit_event payload callback `{slot}`"
            )));
        };
        let ev_json = event_to_json(event);
        eval_starlark_emit_payload(
            callable,
            self.chart.context_record_type.as_ref(),
            &self.type_registry,
            ctx,
            event.event_type(),
            &ev_json,
        )
    }

    fn eval_delay_named(
        &self,
        name: &str,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError> {
        if let Some(ms) = self.callbacks.fixed_delays.get(name) {
            return Ok(*ms);
        }
        if let Some(handler) = self.callbacks.dynamic_delays.get(name) {
            let ce = event_to_chart_event(event);
            return handler(ctx, &ce)
                .map_err(|e| ChartRuntimeError::Execution(format!("delay `{name}`: {e:#}")));
        }
        Err(ChartRuntimeError::Execution(format!(
            "missing delay `{name}`"
        )))
    }

    fn eval_delay_slot(
        &self,
        slot: CallableId,
        ctx: &Value,
        event: &EngineEvent,
    ) -> Result<f64, ChartRuntimeError> {
        let Some(entry) = self.chart.callable(slot) else {
            return Err(ChartRuntimeError::Execution(format!(
                "missing frozen delay callable `{slot}`"
            )));
        };
        let ev_json = event_to_json(event);
        eval_starlark_delay(
            &entry.name,
            &entry.func,
            self.chart.context_record_type.as_ref(),
            &self.type_registry,
            ctx,
            event.event_type(),
            &ev_json,
        )
    }

    fn eval_final_output_slot(
        &self,
        state_key: &str,
        slot: CallableId,
        ctx: &Value,
    ) -> Result<Value, ChartRuntimeError> {
        crate::eval_final_state_output_slot(&self.chart, state_key, slot, ctx)
    }

    fn on_emitted(&self, event: &str, payload: &Value) {
        if let Some(hub) = &self.trace {
            hub.record_emitted(event.to_owned(), payload.clone());
        }
    }

    fn on_send_to(&self, target: &SendTarget, event: &str, payload: &Value) {
        match target {
            SendTarget::Parent => {
                if let Some(parent) = &self.parent_mailbox {
                    parent.send(EngineEvent::external(event, payload.clone()));
                }
            }
            SendTarget::Child(id) => {
                let child = self
                    .child_mailboxes
                    .lock()
                    .ok()
                    .and_then(|map| map.get(id).cloned());
                if let Some(entry) = child {
                    entry
                        .mailbox
                        .send(EngineEvent::external(event, payload.clone()));
                }
            }
            SendTarget::SelfActor => {}
        }
    }
}

pub fn origin_to_value(origin: EventOrigin) -> Value {
    serde_json::to_value(origin).unwrap_or(Value::Null)
}
