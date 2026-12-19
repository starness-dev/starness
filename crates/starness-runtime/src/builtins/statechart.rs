//! Built-in `@starness/statechart` runtime driver for in-process child `StateChart` execution.
//!
//! Runs child statecharts in-process via [`StarnessActor`], sharing the parent's [`TraceHub`]
//! (with `machine_path` + `parent_invoke_id` span correlation), [`UsageTracker`] (rolling child
//! token/cost usage up into the parent budget while enforcing tighter child-scoped caps),
//! `HostCallbacks` (built-in drivers & secret resolver), and automatic `kill_on_drop` cancellation
//! when the invoking parent state exits.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context as _, bail};
use serde_json::{Map, Value, json};
use starness_ir::{BudgetDef, find_secret_marker_path};
use starness_starlark::{CompiledChart, INVOKE_STATECHART_REF_KEY};

use crate::engine::{ActorMailbox, ChildMailboxEntry, ChildMailboxMap};
use crate::trace::{self, ProgressKind, TraceHub};
use crate::{HostCallbacks, StarnessActor, eval_final_state_output, merge_context_patch};

/// Hard safety ceiling on nested `invoke_statechart` recursion depth.
pub const MAX_STATECHART_NESTING_DEPTH: u32 = 32;

/// Task-local execution context propagated from `build_machine_logic_traced` into
/// `builtins/statechart.rs` and `builtins/batch.rs` (`invoke_all` with `statechart_spec`).
#[derive(Clone)]
pub(crate) struct StateChartRuntimeScope {
    pub child_charts: Arc<Vec<Option<Arc<CompiledChart>>>>,
    pub child_charts_by_id: Arc<HashMap<String, Arc<CompiledChart>>>,
    pub callbacks: Arc<HostCallbacks>,
    pub nesting_depth: u32,
    pub parent_mailbox: Option<ActorMailbox>,
    pub parent_children: ChildMailboxMap,
    pub invoke_id: String,
    pub auto_forward: bool,
}

tokio::task_local! {
    static STATECHART_RUNTIME_SCOPE: StateChartRuntimeScope;
}

pub(crate) async fn with_statechart_runtime_scope<F: Future>(
    scope: StateChartRuntimeScope,
    fut: F,
) -> F::Output {
    STATECHART_RUNTIME_SCOPE.scope(scope, fut).await
}

pub(crate) fn current_statechart_runtime_scope() -> Option<StateChartRuntimeScope> {
    STATECHART_RUNTIME_SCOPE.try_with(Clone::clone).ok()
}

/// RAII guard that immediately stops the spawned child [`StarnessActor`] if the parent's
/// async invoke future is dropped (e.g. `INTERRUPT`, `CANCEL`, `after` timeout, or parent
/// `starness.budget.exceeded`).
struct ChildActorDropGuard {
    actor: Option<StarnessActor>,
    parent_children: Option<(ChildMailboxMap, String)>,
}

impl ChildActorDropGuard {
    fn new(actor: StarnessActor, parent_children: ChildMailboxMap, invoke_id: String) -> Self {
        Self {
            actor: Some(actor),
            parent_children: Some((parent_children, invoke_id)),
        }
    }

    fn actor(&self) -> &StarnessActor {
        self.actor.as_ref().expect("guard still holds child actor")
    }

    fn defuse(mut self) -> StarnessActor {
        if let Some((map, id)) = self.parent_children.take()
            && let Ok(mut guard) = map.lock()
        {
            guard.remove(&id);
        }
        self.actor.take().expect("guard still holds child actor")
    }
}

impl Drop for ChildActorDropGuard {
    fn drop(&mut self) {
        if let Some((map, id)) = self.parent_children.take()
            && let Ok(mut guard) = map.lock()
        {
            guard.remove(&id);
        }
        if let Some(actor) = self.actor.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                actor.stop().await;
            });
        }
    }
}

/// Executes a child `StateChart` in-process from `invoke_statechart(...)` or `invoke_all` (`statechart_spec`).
pub async fn execute_statechart(_ctx: Value, input: Value) -> anyhow::Result<Value> {
    let scope = current_statechart_runtime_scope().ok_or_else(|| {
        anyhow::anyhow!(
            "missing StateChartRuntimeScope (ensure the parent statechart is running via StarnessActor)"
        )
    })?;

    let obj = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("invoke_statechart input must be a JSON object"))?;

    let chart_slot = obj
        .get("chart")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    let ref_id = obj
        .get(INVOKE_STATECHART_REF_KEY)
        .and_then(Value::as_str);

    let child_chart = chart_slot
        .and_then(|idx| scope.child_charts.get(idx).and_then(Option::as_ref))
        .or_else(|| ref_id.and_then(|k| scope.child_charts_by_id.get(k)))
        .cloned()
        .ok_or_else(|| {
            let slot_label = chart_slot.map(|i| format!("#{i}"));
            let label = ref_id.or(slot_label.as_deref()).unwrap_or("<unknown>");
            anyhow::anyhow!(
                "child statechart `{label}` not found in parent's compiled child_charts registry"
            )
        })?;

    // Enforce nesting depth bounds (call-site `max_depth` and global safety limit).
    let next_depth = scope.nesting_depth + 1;
    let call_max_depth = obj
        .get("max_depth")
        .and_then(Value::as_u64)
        .map(|d| u32::try_from(d).unwrap_or(u32::MAX));
    let effective_max_depth = call_max_depth
        .map(|d| d.min(MAX_STATECHART_NESTING_DEPTH))
        .unwrap_or(MAX_STATECHART_NESTING_DEPTH);
    if next_depth > effective_max_depth {
        bail!(
            "child statechart `{}` exceeded max nesting depth ({effective_max_depth})",
            child_chart.ir.id
        );
    }

    // Prepare child chart with merged input context.
    let mut run_chart: CompiledChart = (*child_chart).clone();
    if let Some(raw_input) = obj.get("input")
        && !raw_input.is_null()
    {
        if let Some(secret_path) = find_secret_marker_path(raw_input) {
            bail!(
                "secret descriptor at `{secret_path}` cannot be passed into child statechart `{}` context",
                run_chart.ir.id
            );
        }
        merge_context_patch(&mut run_chart.ir.context, raw_input.clone())
            .with_context(|| format!("invalid input for child statechart `{}`", run_chart.ir.id))?;
    }

    // Prepare call-site scoped budget (if any) without inheriting parent's CLI override directly
    // (parent budget is enforced via UsageTracker::with_parent roll-up).
    let mut child_callbacks = (*scope.callbacks).clone().without_budget_override();
    if let Some(budget_val) = obj.get("budget")
        && !budget_val.is_null()
    {
        let call_budget: BudgetDef = serde_json::from_value(budget_val.clone())
            .context("invalid `budget` on invoke_statechart")?;
        child_callbacks = child_callbacks.with_budget(call_budget);
    }

    // Build child TraceHub linked to the parent's TraceHub (shared seq/history/subscribers +
    // parent UsageTracker roll-up).
    let parent_service_scope = trace::current_scope();
    let child_hub = match &parent_service_scope {
        Some(svc_scope) => {
            trace::report_progress(
                ProgressKind::Log,
                format!("starting child statechart `{}`", run_chart.ir.id),
            );
            TraceHub::child_scope(
                &svc_scope.hub,
                run_chart.ir.id.clone(),
                svc_scope.meta.invoke_id.clone(),
                crate::trace_action_labels(&run_chart),
            )
        }
        None => crate::new_trace_hub(&run_chart),
    };

    let started = Instant::now();

    // Spawn child actor inside nested depth scope, guarded by RAII drop cancellation.
    let actor = StarnessActor::spawn_with_hub_depth_and_parent(
        &run_chart,
        child_callbacks,
        Arc::clone(&child_hub),
        next_depth,
        scope.parent_mailbox.clone(),
    )
    .with_context(|| format!("failed to spawn child statechart `{}`", run_chart.ir.id))?;

    if let Ok(mut map) = scope.parent_children.lock() {
        map.insert(
            scope.invoke_id.clone(),
            ChildMailboxEntry {
                mailbox: actor.mailbox(),
                auto_forward: scope.auto_forward,
            },
        );
    }

    let guard = ChildActorDropGuard::new(
        actor,
        Arc::clone(&scope.parent_children),
        scope.invoke_id.clone(),
    );

    // Wait for the child statechart to reach a terminal final_state (or error).
    guard
        .actor()
        .wait_done()
        .await
        .with_context(|| format!("child statechart `{}` failed", run_chart.ir.id))?;

    let finished_actor = guard.defuse();
    let final_states = finished_actor.active_states();
    let final_state = final_states
        .first()
        .cloned()
        .unwrap_or_else(|| "done".to_owned());
    let final_ctx = finished_actor
        .context()
        .await
        .unwrap_or_else(|_| Value::Object(Map::new()));

    // Evaluate dynamic `final_state(output = lambda ctx: ...)` or static output.
    let evaluated_output = eval_final_state_output(&run_chart, &final_state, &final_ctx)
        .with_context(|| {
            format!(
                "failed evaluating terminal output for child statechart `{}` in state `{final_state}`",
                run_chart.ir.id
            )
        })?;

    if parent_service_scope.is_some() {
        trace::report_progress(
            ProgressKind::Log,
            format!(
                "child statechart `{}` finished in `{final_state}`",
                run_chart.ir.id
            ),
        );
    }

    let usage_report = child_hub.usage_tracker().report();
    let duration_ms = started.elapsed().as_millis() as u64;

    Ok(json!({
        "statechart": run_chart.ir.id,
        "final_state": final_state,
        "output": evaluated_output,
        "context": final_ctx,
        "usage": usage_report,
        "duration_ms": duration_ms,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use serde_json::json;
    use starness_ir::{BillingMode, CostSource, TokenUsage};
    use starness_starlark::{InMemoryResolver, compile_with_resolver};

    use crate::atif::{AtifExportMeta, trace_records_to_atif};
    use crate::trace::report_usage;
    use crate::usage::UsageSample;
    use crate::{HostCallbacks, StarnessActor};

    #[tokio::test]
    async fn executes_child_statechart_in_process_with_nested_trace_and_atif() {
        let child_src = r#"
VerifyCtx = record(
    workspace = field(str, "."),
    force = field(bool, False),
)
VerifyOut = record(
    submitted = bool,
    note = field(str, ""),
)
S = state_space("check", "submitted", "needs_rework")
chart = statechart(
    id = "verify_flow",
    initial = S.check,
    context = VerifyCtx(),
    states = {
        S.check: state(
            always = [
                outcome(target = S.submitted, guard = lambda ctx, _ev: ctx.force),
                outcome(target = S.needs_rework),
            ],
        ),
        S.submitted: final_state(output = lambda ctx: VerifyOut(submitted = True, note = "ok:" + ctx.workspace)),
        S.needs_rework: final_state(output = VerifyOut(submitted = False, note = "rework")),
    },
)
"#;
        let parent_src = r#"
load("flows/verify.star", "VerifyCtx", "VerifyOut", verify_chart = "chart")

ParentCtx = record(
    workspace = field(str, "/app"),
    note = field(str, ""),
    child_final = field(str, ""),
)
S = state_space("verify", "done", "rework", "failed")
chart = statechart(
    id = "main_orchestrator",
    initial = S.verify,
    context = ParentCtx(),
    states = {
        S.verify: state(
            invoke = invoke_statechart(
                id = "run_verify",
                chart = verify_chart,
                input = lambda ctx: VerifyCtx(workspace = ctx.workspace, force = True),
                on_done = [
                    outcome(
                        target = S.done,
                        guard = lambda _c, ev: statechart_output(ev, VerifyOut).submitted,
                        assign = lambda ctx, ev: update(
                            ctx,
                            note = statechart_output(ev, VerifyOut).note,
                            child_final = statechart_final_state(ev),
                        ),
                    ),
                    outcome(target = S.rework),
                ],
                on_error = outcome(target = S.failed),
            ),
        ),
        S.done: final_state(output = lambda ctx: {"note": ctx.note, "child_final": ctx.child_final}),
        S.rework: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(HashMap::from([(
            "flows/verify.star".to_owned(),
            child_src.to_owned(),
        )]));
        let compiled = compile_with_resolver("main.star", parent_src, "chart", &resolver)
            .expect("should compile");

        let actor = StarnessActor::spawn_with_builtins(&compiled).expect("should spawn");
        actor.wait_done().await.expect("should finish");

        assert!(actor.is_in("done"));
        let ctx = actor.context().await.unwrap();
        assert_eq!(ctx["note"], json!("ok:/app"));
        assert_eq!(ctx["child_final"], json!("submitted"));
        let out = actor.resolved_output().await.unwrap();
        assert_eq!(out, json!({"note": "ok:/app", "child_final": "submitted"}));

        let history = actor.trace_hub().history();
        assert!(
            history.windows(2).all(|w| w[0].seq < w[1].seq),
            "trace seq must be strictly monotonic across parent and child"
        );
        assert!(
            history.iter().any(|r| {
                r.machine == "verify_flow"
                    && r.parent_invoke_id.as_deref() == Some("run_verify")
                    && r.machine_path.as_deref()
                        == Some(&["main_orchestrator".to_owned(), "verify_flow".to_owned()][..])
            }),
            "expected nested child trace records with machine_path and parent_invoke_id"
        );

        let atif = trace_records_to_atif(&history, Some(&actor.usage_report()), &AtifExportMeta::default());
        assert!(
            atif.steps.iter().any(|s| {
                s.extra
                    .as_ref()
                    .and_then(|e| e.get("starness_invoke_id"))
                    .and_then(|v| v.as_str())
                    == Some("run_verify")
            }),
            "ATIF trajectory should include run_verify step"
        );
    }

    #[tokio::test]
    async fn invoke_all_runs_statechart_specs_in_parallel_preserving_order() {
        let worker_src = r#"
WorkerCtx = record(item = field(str, ""))
WorkerOut = record(upper = str)
S = state_space("work", "done")
chart = statechart(
    id = "worker",
    initial = S.work,
    context = WorkerCtx(),
    states = {
        S.work: state(always = outcome(target = S.done)),
        S.done: final_state(output = lambda ctx: WorkerOut(upper = ctx.item.upper())),
    },
)
"#;
        let parent_src = r#"
load("worker.star", "WorkerCtx", "WorkerOut", worker_chart = "chart")
ParentCtx = record(results = field(list[str], []))
S = state_space("fanout", "done", "failed")

def save_results(ctx, ev):
    items = ev["output"]["results"]
    vals = [statechart_output(it, WorkerOut).upper for it in items]
    return update(ctx, results = vals)

chart = statechart(
    id = "fanout_parent",
    initial = S.fanout,
    context = ParentCtx(),
    states = {
        S.fanout: state(
            invoke = invoke_all(
                id = "run_workers",
                items = lambda _ctx: [
                    batch_item(id = "a", spec = statechart_spec(chart = worker_chart, input = WorkerCtx(item = "alpha"))),
                    batch_item(id = "b", spec = statechart_spec(chart = worker_chart, input = WorkerCtx(item = "beta"))),
                ],
                on_done = outcome(target = S.done, assign = save_results),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(HashMap::from([(
            "worker.star".to_owned(),
            worker_src.to_owned(),
        )]));
        let compiled = compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("should compile");
        let actor = StarnessActor::spawn_with_builtins(&compiled).expect("should spawn");
        actor.wait_done().await.expect("should finish");
        assert!(actor.is_in("done"));
        let ctx = actor.context().await.unwrap();
        assert_eq!(ctx["results"], json!(["ALPHA", "BETA"]));
    }

    #[tokio::test]
    async fn parent_state_exit_cancels_active_child_statechart_and_rolls_up_budget() {
        let child_src = r#"
S = state_space("spend", "wait", "done", "failed")
chart = statechart(
    id = "slow_child",
    initial = S.spend,
    states = {
        S.spend: state(
            invoke = invoke(src = "charge_usage", on_done = S.wait, on_error = S.failed),
        ),
        S.wait: state(
            invoke = invoke(src = "hang_forever", on_done = S.done, on_error = S.failed),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let parent_src = r#"
load("slow_child.star", slow_child = "chart")
S = state_space("running", "cancelled", "budget_hit", "done", "failed")
chart = statechart(
    id = "parent_cancel",
    initial = S.running,
    budget = budget(max_cost_usd = 0.05, on_exceeded = "event"),
    states = {
        S.running: state(
            invoke = invoke_statechart(
                id = "child_run",
                chart = slow_child,
                on_done = S.done,
                on_error = S.failed,
            ),
            on = [
                transition(event = "INTERRUPT", target = S.cancelled),
                transition(event = "starness.budget.exceeded", target = S.budget_hit),
            ],
        ),
        S.cancelled: final_state(),
        S.budget_hit: final_state(),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(HashMap::from([(
            "slow_child.star".to_owned(),
            child_src.to_owned(),
        )]));
        let compiled = compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("should compile");

        let dropped_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped_flag_cb = std::sync::Arc::clone(&dropped_flag);

        struct FlagOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for FlagOnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let callbacks = HostCallbacks::with_builtins()
            .on_async_service("charge_usage", |_ctx, _inp| async move {
                report_usage(UsageSample {
                    provider: "test".to_owned(),
                    model: "test-model".to_owned(),
                    billing: BillingMode::Api,
                    tokens: TokenUsage {
                        input_tokens: 100,
                        output_tokens: 50,
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                        reasoning_tokens: None,
                        total_tokens: 150,
                    },
                    metered_cost_usd: Some(0.10),
                    equivalent_cost_usd: None,
                    cost_source: CostSource::ProviderReported,
                })?;
                Ok(json!({"charged": true}))
            })
            .on_async_service("hang_forever", move |_ctx, _inp| {
                let flag = std::sync::Arc::clone(&dropped_flag_cb);
                async move {
                    let _guard = FlagOnDrop(flag);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(json!({}))
                }
            });

        let actor = StarnessActor::spawn(&compiled, callbacks).expect("should spawn");
        tokio::time::timeout(Duration::from_secs(5), actor.wait_done())
            .await
            .expect("parent should exit on starness.budget.exceeded")
            .expect("actor should finish cleanly");

        assert!(actor.is_in("budget_hit"));
        assert!(
            actor.usage_report().totals.metered_cost_usd >= 0.099,
            "child spend should roll up into parent usage report"
        );
        // Give the spawned child stop task a moment to drop `hang_forever`.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            dropped_flag.load(std::sync::atomic::Ordering::SeqCst),
            "child in-flight invoke should be cancelled via kill_on_drop when parent exits state"
        );
    }

    #[tokio::test]
    async fn exposes_isolated_child_usage_and_duration_in_on_done() {
        let child_src = r#"
ChildCtx = record(label = field(str, ""))
S = state_space("work", "done")
chart = statechart(
    id = "metered_child",
    initial = S.work,
    context = ChildCtx(),
    states = {
        S.work: state(
            invoke = invoke(
                src = "meter_call",
                input = lambda ctx: {"label": ctx.label},
                on_done = S.done,
            ),
        ),
        S.done: final_state(output = {"ok": True}),
    },
)
"#;
        let parent_src = r#"
load("metered_child.star", "ChildCtx", child_chart = "chart")
load("@starness/statechart", "StateChartUsage", "invoke_statechart", "statechart_duration_ms", "statechart_usage")

ParentCtx = record(
    a_tokens = field(int, 0),
    a_cost = field(float, 0.0),
    a_calls = field(int, 0),
    a_duration_ms = field(int, -1),
    b_tokens = field(int, 0),
    b_cost = field(float, 0.0),
    b_calls = field(int, 0),
    b_model_tokens = field(int, 0),
)
S = state_space("run_a", "run_b", "done")

def save_a(ctx: ParentCtx, ev: dict) -> ParentCtx:
    u: StateChartUsage = statechart_usage(ev)
    return update(
        ctx,
        a_tokens = u.totals.tokens.total_tokens,
        a_cost = u.totals.metered_cost_usd,
        a_calls = u.totals.calls,
        a_duration_ms = statechart_duration_ms(ev),
    )

def save_b(ctx: ParentCtx, ev: dict) -> ParentCtx:
    u: StateChartUsage = statechart_usage(ev)
    model_b = u.by_model["test:model-b"]
    return update(
        ctx,
        b_tokens = u.totals.tokens.total_tokens,
        b_cost = u.totals.metered_cost_usd,
        b_calls = u.totals.calls,
        b_model_tokens = model_b.tokens.total_tokens,
    )

chart = statechart(
    id = "usage_parent",
    initial = S.run_a,
    context = ParentCtx(),
    states = {
        S.run_a: state(
            invoke = invoke_statechart(
                id = "child_a",
                chart = child_chart,
                input = ChildCtx(label = "a"),
                on_done = outcome(target = S.run_b, assign = save_a),
            ),
        ),
        S.run_b: state(
            invoke = invoke_statechart(
                id = "child_b",
                chart = child_chart,
                input = ChildCtx(label = "b"),
                on_done = outcome(target = S.done, assign = save_b),
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(HashMap::from([(
            "metered_child.star".to_owned(),
            child_src.to_owned(),
        )]));
        let compiled = compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("should compile");

        let callbacks = HostCallbacks::with_builtins().on_async_service(
            "meter_call",
            |_ctx, inp| async move {
                let label = inp
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                if label == "a" {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    report_usage(UsageSample {
                        provider: "test".to_owned(),
                        model: "model-a".to_owned(),
                        billing: BillingMode::Api,
                        tokens: TokenUsage {
                            input_tokens: 120,
                            output_tokens: 30,
                            cache_read_tokens: None,
                            cache_write_tokens: None,
                            reasoning_tokens: None,
                            total_tokens: 150,
                        },
                        metered_cost_usd: Some(0.05),
                        equivalent_cost_usd: None,
                        cost_source: CostSource::ProviderReported,
                    })?;
                } else {
                    report_usage(UsageSample {
                        provider: "test".to_owned(),
                        model: "model-b".to_owned(),
                        billing: BillingMode::Api,
                        tokens: TokenUsage {
                            input_tokens: 400,
                            output_tokens: 100,
                            cache_read_tokens: None,
                            cache_write_tokens: None,
                            reasoning_tokens: None,
                            total_tokens: 500,
                        },
                        metered_cost_usd: Some(0.20),
                        equivalent_cost_usd: None,
                        cost_source: CostSource::ProviderReported,
                    })?;
                }
                Ok(json!({"label": label}))
            },
        );

        let actor = StarnessActor::spawn(&compiled, callbacks).expect("should spawn");
        actor.wait_done().await.expect("parent should finish");
        assert!(actor.is_in("done"));

        let ctx = actor.context().await.expect("context");
        assert_eq!(ctx["a_tokens"].as_i64(), Some(150));
        assert!((ctx["a_cost"].as_f64().unwrap() - 0.05).abs() < 1e-6);
        assert_eq!(ctx["a_calls"].as_i64(), Some(1));
        assert!(
            ctx["a_duration_ms"].as_i64().unwrap_or(-1) >= 1,
            "expected positive duration_ms for child_a, got {:?}",
            ctx["a_duration_ms"]
        );

        assert_eq!(ctx["b_tokens"].as_i64(), Some(500));
        assert!((ctx["b_cost"].as_f64().unwrap() - 0.20).abs() < 1e-6);
        assert_eq!(ctx["b_calls"].as_i64(), Some(1));
        assert_eq!(ctx["b_model_tokens"].as_i64(), Some(500));

        let parent_totals = actor.usage_report().totals;
        assert_eq!(parent_totals.tokens.total_tokens, 650);
        assert_eq!(parent_totals.calls, 2);
        assert!((parent_totals.metered_cost_usd - 0.25).abs() < 1e-6);
    }
}
