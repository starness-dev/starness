//! Built-in `@starness/statechart` runtime driver for in-process child `StateChart` execution.
//!
//! Runs child statecharts in-process via [`StarnessActor`], sharing the parent's [`TraceHub`]
//! (with `machine_path` + `parent_invoke_id` span correlation), [`UsageTracker`] (rolling child
//! token/cost usage up into the parent budget while enforcing tighter child-scoped caps),
//! `HostCallbacks` (built-in drivers & secret resolver), and automatic `kill_on_drop` cancellation
//! when the invoking parent state exits.

use std::sync::Arc;
use std::time::Instant;


use anyhow::{Context as _, bail};
use serde_json::{Map, Value, json};
use starness_ir::BudgetOverride;
use starness_starlark::INVOKE_STATECHART_REF_KEY;

use crate::engine::{ChildMailboxEntry, ChildMailboxMap};
use crate::exec_ctx::ExecCtx;
use crate::trace::ProgressKind;
use crate::StarnessActor;

/// Hard safety ceiling on nested `invoke_statechart` recursion depth.
pub const MAX_STATECHART_NESTING_DEPTH: u32 = 32;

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
pub async fn execute_statechart(
    exec: &ExecCtx,
    _ctx: Value,
    input: Value,
) -> anyhow::Result<Value> {
    let scope = exec.statechart_runtime().ok_or_else(|| {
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

    let raw_input = obj.get("input");

    // Prepare call-site scoped budget (if any) without inheriting parent's CLI override directly
    // (parent budget is enforced via UsageTracker::with_parent roll-up).
    let mut child_callbacks = (*scope.callbacks).clone().without_budget_override();
    if let Some(budget_val) = obj.get("budget")
        && !budget_val.is_null()
    {
        let call_budget: BudgetOverride = serde_json::from_value(budget_val.clone())
            .context("invalid `budget` on invoke_statechart")?;
        child_callbacks = child_callbacks.with_budget_override(call_budget);
    }

    let parent_ref = exec
        .trace_hub()
        .zip(exec.invoke_meta())
        .map(|(hub, meta)| {
            exec.report_progress(
                ProgressKind::Log,
                format!("starting child statechart `{}`", child_chart.ir.id),
            );
            (hub, meta.invoke_id.as_str())
        });
    let started = Instant::now();
    let actor = StarnessActor::spawn_with_parent_depth_clock_and_input(
        &child_chart,
        child_callbacks,
        parent_ref,
        next_depth,
        scope.parent_mailbox.clone(),
        Arc::clone(exec.clock()),
        raw_input,
    )
    .with_context(|| format!("failed to spawn child statechart `{}`", child_chart.ir.id))?;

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

    // Wait for the child statechart to reach a terminal final_state (or error), or stop
    // synchronously if the parent cancels this invocation.
    let wait_res = tokio::select! {
        res = guard.actor().wait_done() => Some(res),
        () = exec.cancelled() => None,
    };
    let Some(wait_res) = wait_res else {
        let actor = guard.defuse();
        actor.stop().await;
        bail!("child statechart `{}` cancelled", child_chart.ir.id);
    };
    wait_res.with_context(|| format!("child statechart `{}` failed", child_chart.ir.id))?;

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

    // Native terminal output evaluated by the engine on entering the `Final` state.
    let evaluated_output = finished_actor.output();

    if parent_ref.is_some() {
        exec.report_progress(
            ProgressKind::Log,
            format!(
                "child statechart `{}` finished in `{final_state}`",
                child_chart.ir.id
            ),
        );
    }

    let usage_report = finished_actor.trace_hub().usage_tracker().report();
    let duration_ms = started.elapsed().as_millis() as u64;

    Ok(json!({
        "statechart": child_chart.ir.id,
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
    use starness_ir::{CostSource, ResolvedBilling, TokenUsage};
    use starness_starlark::{InMemoryResolver, compile_with_resolver};

    use crate::atif::{AtifExportMeta, trace_records_to_atif};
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
            .on_async_service("charge_usage", |exec, _ctx, _inp| async move {
                exec.report_usage(UsageSample {
                    provider: "test".to_owned(),
                    model: "test-model".to_owned(),
                    billing: ResolvedBilling::Api,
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
            .on_async_service("hang_forever", move |_exec, _ctx, _inp| {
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
            |exec, _ctx, inp| async move {
                let label = inp
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                if label == "a" {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    exec.report_usage(UsageSample {
                        provider: "test".to_owned(),
                        model: "model-a".to_owned(),
                        billing: ResolvedBilling::Api,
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
                    exec.report_usage(UsageSample {
                        provider: "test".to_owned(),
                        model: "model-b".to_owned(),
                        billing: ResolvedBilling::Api,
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

    #[tokio::test]
    async fn typed_launch_input_separates_input_from_context_rejects_secrets_and_dispatches_on_final()
    {
        let child_src = r#"
ChildInput = record(
    item = str,
    approve = field(bool, True),
)
ChildCtx = record(
    label = str,
    approved = bool,
)
ChildOut = record(summary = str)
S = state_space("check", "approved", "rejected")
chart = statechart(
    id = "typed_child",
    input = ChildInput,
    context = lambda inp: ChildCtx(label = "item:" + inp.item, approved = inp.approve),
    initial = S.check,
    states = {
        S.check: state(
            always = [
                outcome(target = S.approved, guard = lambda ctx, _ev: ctx.approved),
                outcome(target = S.rejected),
            ],
        ),
        S.approved: final_state(output = lambda ctx: ChildOut(summary = "ok:" + ctx.label)),
        S.rejected: final_state(output = lambda ctx: ChildOut(summary = "no:" + ctx.label)),
    },
)
"#;
        let parent_src = r#"
load("child.star", "ChildInput", "ChildOut", ChildS = "S", child_chart = "chart")
ParentCtx = record(
    approve = field(bool, False),
    branch = field(str, ""),
    summary = field(str, ""),
)
S = state_space("run", "went_approved", "went_rejected", "failed")
chart = statechart(
    id = "typed_parent",
    initial = S.run,
    context = ParentCtx(),
    states = {
        S.run: state(
            invoke = invoke_statechart(
                id = "check_child",
                chart = child_chart,
                input = lambda ctx: ChildInput(item = "abc", approve = ctx.approve),
                on_final = {
                    ChildS.approved: outcome(
                        target = S.went_approved,
                        assign = lambda ctx, ev: update(ctx, branch = "approved", summary = statechart_output(ev, ChildOut).summary),
                    ),
                    ChildS.rejected: outcome(
                        target = S.went_rejected,
                        assign = lambda ctx, ev: update(ctx, branch = "rejected", summary = statechart_output(ev, ChildOut).summary),
                    ),
                },
                on_error = S.failed,
            ),
        ),
        S.went_approved: final_state(),
        S.went_rejected: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let child_compiled =
            starness_starlark::compile_starlark_str("child.star", child_src, Some("chart"))
                .expect("child compiles");
        assert!(child_compiled.ir.schema.input.is_some());
        assert!(child_compiled.context_init_callable.is_some());
        let original_ctx = child_compiled.ir.context.clone();

        // Direct launch with input must not mutate compiled chart IR context.
        let launched = StarnessActor::spawn_with_input(
            &child_compiled,
            HostCallbacks::with_builtins(),
            Some(&json!({"item": "direct", "approve": true})),
        )
        .expect("spawn_with_input should succeed");
        launched.wait_done().await.expect("child should finish");
        assert_eq!(child_compiled.ir.context, original_ctx);
        assert_eq!(launched.output(), json!({"summary": "ok:item:direct"}));

        // Secret marker in launch input must be rejected.
        let secret_err = StarnessActor::spawn_with_input(
            &child_compiled,
            HostCallbacks::with_builtins(),
            Some(&json!({"item": {"__starness_secret__": {"name": "API_KEY", "source": "env"}}, "approve": true})),
        );
        assert!(
            secret_err.is_err(),
            "secret descriptor in launch input must be rejected"
        );

        // Parent `on_final` dispatches strictly by child final state.
        let resolver = InMemoryResolver::new(HashMap::from([(
            "child.star".to_owned(),
            child_src.to_owned(),
        )]));
        let parent_compiled = compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("parent compiles");
        let parent = StarnessActor::spawn_with_builtins(&parent_compiled).expect("parent spawns");
        parent.wait_done().await.expect("parent finishes");
        assert!(parent.is_in("went_rejected"));
        let pctx = parent.context().await.unwrap();
        assert_eq!(pctx["branch"], json!("rejected"));
        assert_eq!(pctx["summary"], json!("no:item:abc"));
    }

    #[tokio::test]
    async fn structured_cancellation_stops_child_actor_before_returning() {
        use std::sync::Arc;
        use std::sync::Mutex;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        use crate::engine::ChildMailboxMap;
        use crate::exec_ctx::{ExecCtx, StateChartRuntimeScope};

        let child_src = r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "slow_child",
    initial = S.waiting,
    states = {
        S.waiting: state(invoke = invoke(src = "BLOCK", input = {}, on_done = S.done)),
        S.done: final_state(),
    },
)
"#;
        let child_compiled = Arc::new(
            starness_starlark::compile_starlark_str("slow.star", child_src, Some("chart"))
                .expect("child compiles"),
        );

        let started = Arc::new(Notify::new());
        let stopped = Arc::new(Notify::new());
        let started_cb = Arc::clone(&started);
        let stopped_cb = Arc::clone(&stopped);
        let callbacks = Arc::new(HostCallbacks::default().on_async_service(
            "BLOCK",
            move |_exec, _ctx, _inp| {
                let started_cb = Arc::clone(&started_cb);
                let stopped_cb = Arc::clone(&stopped_cb);
                async move {
                    started_cb.notify_one();
                    struct Guard(Arc<Notify>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            self.0.notify_one();
                        }
                    }
                    let _g = Guard(stopped_cb);
                    std::future::pending::<anyhow::Result<serde_json::Value>>().await
                }
            },
        ));

        let cancel = CancellationToken::new();
        let child_mailboxes: ChildMailboxMap = Arc::new(Mutex::new(HashMap::new()));
        let exec = ExecCtx::empty()
            .with_cancel_token(cancel.clone())
            .with_statecharts(Some(StateChartRuntimeScope {
                child_charts: Arc::new(vec![Some(Arc::clone(&child_compiled))]),
                child_charts_by_id: Arc::new(HashMap::from([(
                    "slow_child".to_owned(),
                    Arc::clone(&child_compiled),
                )])),
                callbacks,
                nesting_depth: 0,
                parent_mailbox: None,
                parent_children: Arc::clone(&child_mailboxes),
                invoke_id: "inv_slow".to_owned(),
                auto_forward: false,
            }));

        let task = tokio::spawn(async move {
            super::execute_statechart(&exec, json!({}), json!({"chart": 0})).await
        });

        started.notified().await;
        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("execute_statechart should return promptly after cancel")
            .expect("task should not panic");
        let err = res.expect_err("cancelled child should return Err");
        assert!(err.to_string().contains("cancelled"), "unexpected: {err}");
        // Child actor must already be stopped before execute_statechart returned.
        assert!(
            child_mailboxes.lock().unwrap().is_empty(),
            "child mailbox entry must be removed before execute_statechart returns"
        );
        tokio::time::timeout(Duration::from_secs(1), stopped.notified())
            .await
            .expect("child BLOCK service must be torn down");
    }

    #[tokio::test]
    async fn launch_input_rejects_wrong_type_missing_required_and_secret_returning_factory() {
        let src = r#"
In = record(
    item = str,
    count = int,
)
Ctx = record(
    label = str,
    count = int,
)
S = state_space("done")
chart = statechart(
    id = "strict_input",
    input = In,
    context = lambda inp: Ctx(label = inp.item, count = inp.count),
    initial = S.done,
    states = {
        S.done: final_state(output = lambda ctx: {"label": ctx.label, "count": ctx.count}),
    },
)
"#;
        let compiled = starness_starlark::compile_starlark_str("strict.star", src, Some("chart"))
            .expect("compile strict_input");

        // Wrong field type (`count` is string instead of int).
        let wrong_msg = match StarnessActor::spawn_with_input(
            &compiled,
            HostCallbacks::with_builtins(),
            Some(&json!({"item": "ok", "count": "not-an-int"})),
        ) {
            Ok(_) => panic!("wrong field type in launch input must fail"),
            Err(e) => e.to_string(),
        };
        assert!(
            wrong_msg.contains("invalid launch input") || wrong_msg.contains("count"),
            "unexpected wrong-type error: {wrong_msg}"
        );

        // Missing required field (`item`).
        let missing_msg = match StarnessActor::spawn_with_input(
            &compiled,
            HostCallbacks::with_builtins(),
            Some(&json!({"count": 3})),
        ) {
            Ok(_) => panic!("missing required field in launch input must fail"),
            Err(e) => e.to_string(),
        };
        assert!(
            missing_msg.contains("item") || missing_msg.contains("invalid launch input"),
            "unexpected missing-field error: {missing_msg}"
        );

        // Missing input altogether (`None`) when required fields exist.
        let none_err = StarnessActor::spawn_with_input(
            &compiled,
            HostCallbacks::with_builtins(),
            None,
        );
        assert!(none_err.is_err(), "omitted required launch input must fail");

        // `context = lambda inp: ...` factory returning a `secret(...)` must be rejected at launch.
        let secret_factory_src = r#"
load("@starness/secrets", "secret")
In = record(env_var = str)
S = state_space("done")
chart = statechart(
    id = "secret_factory",
    input = In,
    context = lambda inp: {"tok": secret(inp.env_var)},
    initial = S.done,
    states = {
        S.done: final_state(),
    },
)
"#;
        let secret_factory_compiled =
            starness_starlark::compile_starlark_str("secret_factory.star", secret_factory_src, Some("chart"))
                .expect("secret factory compiles (rejected dynamically at launch)");
        let err_str = match StarnessActor::spawn_with_input(
            &secret_factory_compiled,
            HostCallbacks::with_builtins(),
            Some(&json!({"env_var": "MY_SECRET_TOKEN"})),
        ) {
            Ok(_) => panic!("secret-returning factory must fail"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err_str.contains("secret") || err_str.contains("MY_SECRET_TOKEN"),
            "unexpected secret-factory error: {err_str}"
        );
    }

    #[tokio::test]
    async fn recursive_three_level_cancel_stops_child_and_grandchild_and_enforces_max_depth() {
        use std::sync::Arc;
        use std::sync::Mutex;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        use crate::engine::ChildMailboxMap;
        use crate::exec_ctx::{ExecCtx, StateChartRuntimeScope};

        let grandchild_src = r#"
S = state_space("leaf_wait", "done")
chart = statechart(
    id = "grandchild",
    initial = S.leaf_wait,
    states = {
        S.leaf_wait: state(invoke = invoke(src = "LEAF_BLOCK", input = {}, on_done = S.done)),
        S.done: final_state(),
    },
)
"#;
        let child_src = r#"
load("grandchild.star", grandchild_chart = "chart")
S = state_space("run_gc", "done")
chart = statechart(
    id = "middle_child",
    initial = S.run_gc,
    states = {
        S.run_gc: state(
            invoke = invoke_statechart(
                id = "gc_inv",
                chart = grandchild_chart,
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let parent_src = r#"
load("child.star", child_chart = "chart")
S = state_space("run_child", "done")
chart = statechart(
    id = "top_parent",
    initial = S.run_child,
    states = {
        S.run_child: state(
            invoke = invoke_statechart(
                id = "mid_inv",
                chart = child_chart,
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(HashMap::from([
            ("grandchild.star".to_owned(), grandchild_src.to_owned()),
            ("child.star".to_owned(), child_src.to_owned()),
        ]));
        let middle_compiled = Arc::new(
            compile_with_resolver("child.star", child_src, "chart", &resolver)
                .expect("middle child compiles"),
        );
        let parent_compiled =
            compile_with_resolver("parent.star", parent_src, "chart", &resolver)
                .expect("top parent compiles");

        let leaf_started = Arc::new(Notify::new());
        let leaf_stopped = Arc::new(Notify::new());
        let leaf_stopped_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started_cb = Arc::clone(&leaf_started);
        let stopped_cb = Arc::clone(&leaf_stopped);
        let stopped_flag_cb = Arc::clone(&leaf_stopped_flag);
        let callbacks = Arc::new(HostCallbacks::with_builtins().on_async_service(
            "LEAF_BLOCK",
            move |_exec, _ctx, _inp| {
                let started_cb = Arc::clone(&started_cb);
                let stopped_cb = Arc::clone(&stopped_cb);
                let stopped_flag_cb = Arc::clone(&stopped_flag_cb);
                async move {
                    started_cb.notify_one();
                    struct Guard(Arc<Notify>, Arc<std::sync::atomic::AtomicBool>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            self.1.store(true, std::sync::atomic::Ordering::SeqCst);
                            self.0.notify_one();
                        }
                    }
                    let _g = Guard(stopped_cb, stopped_flag_cb);
                    std::future::pending::<anyhow::Result<serde_json::Value>>().await
                }
            },
        ));

        // 1. Direct execute_statechart cancel stops middle child AND grandchild synchronously.
        let cancel = CancellationToken::new();
        let child_mailboxes: ChildMailboxMap = Arc::new(Mutex::new(HashMap::new()));
        let exec = ExecCtx::empty()
            .with_cancel_token(cancel.clone())
            .with_statecharts(Some(StateChartRuntimeScope {
                child_charts: Arc::new(vec![Some(Arc::clone(&middle_compiled))]),
                child_charts_by_id: Arc::new(HashMap::from([(
                    "middle_child".to_owned(),
                    Arc::clone(&middle_compiled),
                )])),
                callbacks: Arc::clone(&callbacks),
                nesting_depth: 0,
                parent_mailbox: None,
                parent_children: Arc::clone(&child_mailboxes),
                invoke_id: "inv_mid".to_owned(),
                auto_forward: false,
            }));

        let task = tokio::spawn(async move {
            super::execute_statechart(&exec, json!({}), json!({"chart": 0})).await
        });
        tokio::time::timeout(Duration::from_secs(5), leaf_started.notified())
            .await
            .expect("grandchild LEAF_BLOCK should start");

        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("execute_statechart must return promptly after cancel")
            .expect("task join");
        assert!(res.is_err(), "cancelled 3-level tree must return Err");
        assert!(
            child_mailboxes.lock().unwrap().is_empty(),
            "parent child mailbox must be cleared before execute_statechart returns"
        );
        assert!(
            leaf_stopped_flag.load(std::sync::atomic::Ordering::SeqCst),
            "grandchild LEAF_BLOCK drop guard must run before parent cancel returns"
        );

        // 2. Full StarnessActor 3-level tree stop also cascades synchronously.
        leaf_stopped_flag.store(false, std::sync::atomic::Ordering::SeqCst);
        let parent_actor = StarnessActor::spawn(&parent_compiled, (*callbacks).clone())
            .expect("top parent spawns");
        tokio::time::timeout(Duration::from_secs(5), leaf_started.notified())
            .await
            .expect("grandchild LEAF_BLOCK starts under parent actor");
        parent_actor.stop().await;
        assert!(
            leaf_stopped_flag.load(std::sync::atomic::Ordering::SeqCst),
            "stopping top parent actor must stop grandchild before returning"
        );
        assert_eq!(parent_actor.subscribe().borrow().in_flight_invokes, 0);

        // 3. Exceeding `max_depth` returns a clean depth error.
        let depth_exec = ExecCtx::empty().with_statecharts(Some(StateChartRuntimeScope {
            child_charts: Arc::new(vec![Some(Arc::clone(&middle_compiled))]),
            child_charts_by_id: Arc::new(HashMap::from([(
                "middle_child".to_owned(),
                Arc::clone(&middle_compiled),
            )])),
            callbacks,
            nesting_depth: 1,
            parent_mailbox: None,
            parent_children: Arc::new(Mutex::new(HashMap::new())),
            invoke_id: "inv_depth".to_owned(),
            auto_forward: false,
        }));
        let depth_err = super::execute_statechart(
            &depth_exec,
            json!({}),
            json!({"chart": 0, "max_depth": 1}),
        )
        .await
        .expect_err("exceeding max_depth must fail");
        assert!(
            depth_err.to_string().contains("max nesting depth"),
            "unexpected depth error: {depth_err}"
        );
    }

    #[tokio::test]
    async fn on_final_unlisted_child_final_state_falls_back_to_on_done() {
        let child_src = r#"
Ctx = record(mode = field(str, "other"))
S = state_space("check", "approved", "other_done")
chart = statechart(
    id = "fallback_child",
    context = Ctx(),
    initial = S.check,
    states = {
        S.check: state(
            always = [
                outcome(target = S.approved, guard = lambda ctx, _ev: ctx.mode == "approved"),
                outcome(target = S.other_done),
            ],
        ),
        S.approved: final_state(output = lambda _ctx: {"via": "approved"}),
        S.other_done: final_state(output = lambda _ctx: {"via": "other_done"}),
    },
)
"#;
        let parent_src = r#"
load("child.star", ChildS = "S", child_chart = "chart")
ParentCtx = record(route = field(str, ""), via = field(str, ""))
S = state_space("run", "went_approved", "went_fallback", "failed")
chart = statechart(
    id = "fallback_parent",
    initial = S.run,
    context = ParentCtx(),
    states = {
        S.run: state(
            invoke = invoke_statechart(
                id = "fb",
                chart = child_chart,
                on_final = {
                    ChildS.approved: outcome(
                        target = S.went_approved,
                        assign = lambda ctx, ev: update(ctx, route = "on_final", via = ev["output"]["output"]["via"]),
                    ),
                },
                on_done = outcome(
                    target = S.went_fallback,
                    assign = lambda ctx, ev: update(ctx, route = "on_done", via = ev["output"]["output"]["via"]),
                ),
                on_error = S.failed,
            ),
        ),
        S.went_approved: final_state(),
        S.went_fallback: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(HashMap::from([(
            "child.star".to_owned(),
            child_src.to_owned(),
        )]));
        let parent_compiled = compile_with_resolver("parent.star", parent_src, "chart", &resolver)
            .expect("parent compiles");
        let parent = StarnessActor::spawn_with_builtins(&parent_compiled).expect("parent spawns");
        parent.wait_done().await.expect("parent finishes");
        assert!(
            parent.is_in("went_fallback"),
            "expected fallback via on_done, got {:?}",
            parent.active_states()
        );
        let ctx = parent.context().await.unwrap();
        assert_eq!(ctx["route"], json!("on_done"));
        assert_eq!(ctx["via"], json!("other_done"));
    }
}
