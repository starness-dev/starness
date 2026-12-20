//! Deterministic offline test runner for `@starness/test` suites.
//!
//! Wires a synchronous [`StubInvoker`] into [`StarnessSyncRunner`] (backed by `SimulatedClock`)
//! so all built-in effect domains (`decide`, `llm`, `acp`, `exec`, `mcp`, `http`, `batch`) run
//! deterministically without touching the network, filesystem, or OS processes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::values::structs::AllocStruct;
use starlark::values::{Heap, OwnedFrozenValue, Value as StarlarkValue};
use starness_ir::{
    BudgetOverride, BuiltinService, SECRET_MARKER_KEY, StateId, StateNodeDef, StatePath,
};
use starness_starlark::{
    AcpStubOutput, ArtifactMode, CompiledAgentTool, CompiledChart, CompiledTestSuite,
    DecideStubOutput, DecisionAnswerVal, ExecStubOutput, Expectation, HttpStubOutput,
    INVOKE_STATECHART_REF_KEY, InvokeKind, LlmStubOutput, McpStubOutput, ScenarioSpec,
    ScenarioStep, StateChartStubOutput, StubError, StubKey, StubPayload, StubPlan, StubResult,
    StubSpec, ToolCallVal, alloc_plain_json, with_active_type_registry,
};

use crate::builtins::mcp::eval_and_validate_artifact;
use crate::driver::{EffectDriver, EffectFuture};
use crate::exec_ctx::{ExecCtx, ToolRuntimeScope};
use crate::trace::TraceEvent;
use crate::{HostCallbacks, StarnessSyncRunner};

/// Recorded invocation stored in [`StubInvoker`]'s append-only execution log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedInvocation {
    pub seq: usize,
    pub state: StateId,
    pub branch: Option<String>,
    pub invoke_id: Option<String>,
    pub virtual_timestamp_ms: u64,
    pub request: InvocationRequest,
    pub outcome: StubResult,
}

/// Domain-typed boundary request captured by [`StubInvoker`] (with secrets redacted).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InvocationRequest {
    Decide {
        provider: String,
        evidence: BTreeMap<String, JsonValue>,
        questions: Vec<String>,
    },
    Llm {
        model: String,
        system: Option<String>,
        prompt: String,
        tools: Vec<String>,
    },
    Acp {
        agent_id: String,
        harness: String,
        /// `AgentProtocol` (`ACP`, `CLAUDE_CLI`, `CODEX_CLI`, `AGY_CLI`) and driver `config`
        /// (`permission_mode`, `sandbox`, ...) so tests can assert harness permissions.
        #[serde(default)]
        protocol: String,
        #[serde(default)]
        config: BTreeMap<String, JsonValue>,
        prompt: String,
        declared_tools: Vec<String>,
    },
    Exec {
        cmd: Vec<String>,
        cwd: Option<String>,
        /// Keys only — secret values are never recorded in clear text.
        env_keys: Vec<String>,
    },
    Mcp {
        server: String,
        tool: String,
        args: BTreeMap<String, JsonValue>,
    },
    Http {
        method: String,
        url: String,
        /// Redacted for `secret(...)` taint.
        headers: BTreeMap<String, String>,
        body: Option<String>,
        json: Option<JsonValue>,
    },
    StateChart {
        chart_id: String,
        input: JsonValue,
    },
}

impl InvocationRequest {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Decide { .. } => "decide",
            Self::Llm { .. } => "llm",
            Self::Acp { .. } => "acp",
            Self::Exec { .. } => "exec",
            Self::Mcp { .. } => "mcp",
            Self::Http { .. } => "http",
            Self::StateChart { .. } => "statechart",
        }
    }
}

/// Fatal test-harness abort that immediately stops a scenario (distinct from stubbed `on_error`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ScenarioAbort {
    UnstubbedInvoke {
        state: String,
        kind: String,
        detail: String,
    },
    StubExhausted {
        key: String,
        state: String,
    },
    DynamicStubError {
        key: String,
        message: String,
    },
}

/// Result of running a single scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub name: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub transitions: usize,
    pub final_states: Vec<String>,
    pub terminal: bool,
    pub failures: Vec<String>,
    pub invocations: Vec<RecordedInvocation>,
}

/// Result of running an entire `@starness/test` suite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestSuiteReport {
    pub machine_id: String,
    pub passed: usize,
    pub failed: usize,
    pub duration_ms: u64,
    pub scenarios: Vec<ScenarioReport>,
}

impl TestSuiteReport {
    pub fn all_passed(&self) -> bool {
        self.failed == 0
    }
}

/// Executes all scenarios (optionally filtered by substring `filter`) in a [`CompiledTestSuite`].
pub fn run_test_suite(suite: &CompiledTestSuite, filter: Option<&str>) -> TestSuiteReport {
    let started = Instant::now();
    let mut reports = Vec::new();
    let mut passed = 0usize;
    let mut failed = 0usize;

    for scenario in &suite.scenarios {
        if let Some(pat) = filter
            && !scenario.name.contains(pat)
        {
            continue;
        }
        let rep = run_scenario(suite, scenario);
        if rep.passed {
            passed += 1;
        } else {
            failed += 1;
        }
        reports.push(rep);
    }

    TestSuiteReport {
        machine_id: suite.chart.ir.id.clone(),
        passed,
        failed,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        scenarios: reports,
    }
}

enum RuntimeStubState {
    Static(StubResult),
    Sequence {
        queue: VecDeque<StubResult>,
        last: Option<StubResult>,
        repeat_last: bool,
    },
    Dynamic {
        callback_slot: usize,
        kind: InvokeKind,
    },
}

struct StubInvokerState {
    plans: BTreeMap<StubKey, RuntimeStubState>,
    recorded: Vec<RecordedInvocation>,
    abort: Option<ScenarioAbort>,
}

/// Synchronous in-memory effect invoker that resolves stubs structurally and logs every boundary call.
pub struct StubInvoker {
    inner: Mutex<StubInvokerState>,
    parent_map: HashMap<String, String>,
    virtual_time_ms: AtomicU64,
    chart: CompiledChart,
    callbacks: Vec<OwnedFrozenValue>,
}

impl StubInvoker {
    fn new(
        chart: CompiledChart,
        stubs: BTreeMap<StubKey, StubSpec>,
        callbacks: Vec<OwnedFrozenValue>,
    ) -> Self {
        let mut parent_map = HashMap::new();
        collect_parent_map(None, &chart.ir.states, &mut parent_map);

        let mut plans = BTreeMap::new();
        for (key, spec) in stubs {
            let state = match spec.plan {
                StubPlan::Static(res) => RuntimeStubState::Static(res),
                StubPlan::Sequence { items, repeat_last } => {
                    let last = items.last().cloned();
                    RuntimeStubState::Sequence {
                        queue: VecDeque::from(items),
                        last,
                        repeat_last,
                    }
                }
                StubPlan::Dynamic { callback_slot } => RuntimeStubState::Dynamic {
                    callback_slot,
                    kind: spec.kind,
                },
            };
            plans.insert(key, state);
        }

        Self {
            inner: Mutex::new(StubInvokerState {
                plans,
                recorded: Vec::new(),
                abort: None,
            }),
            parent_map,
            virtual_time_ms: AtomicU64::new(0),
            chart,
            callbacks,
        }
    }

    fn advance_clock(&self, ms: u64) {
        self.virtual_time_ms.fetch_add(ms, Ordering::Relaxed);
    }

    fn now_ms(&self) -> u64 {
        self.virtual_time_ms.load(Ordering::Relaxed)
    }

    fn take_abort(&self) -> Option<ScenarioAbort> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort
            .clone()
    }

    fn recorded(&self) -> Vec<RecordedInvocation> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recorded
            .clone()
    }

    fn ancestors_of(&self, state: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = state;
        while let Some(p) = self.parent_map.get(cur) {
            out.push(p.clone());
            cur = p.as_str();
        }
        out
    }

    /// Resolves the matching `StubKey` in priority order and returns its next `StubResult`.
    #[allow(clippy::too_many_arguments)]
    fn resolve_and_invoke(
        &self,
        kind: InvokeKind,
        state: &str,
        invoke_id: Option<&str>,
        branch_name: Option<&str>,
        agent_id: Option<&str>,
        batch_item_id: Option<&str>,
        mcp_pair: Option<(&str, &str)>,
        request: InvocationRequest,
    ) -> anyhow::Result<StubPayload> {
        let branch = branch_name
            .map(str::to_owned)
            .or_else(|| self.parent_map.get(state).cloned());
        let ancestors = self.ancestors_of(state);

        let mut candidates: Vec<StubKey> = Vec::new();
        if let Some((server, tool)) = mcp_pair {
            candidates.push(StubKey::McpTool {
                server: server.to_owned(),
                tool: tool.to_owned(),
            });
        }

        let mut target_ids: Vec<&str> = Vec::new();
        if let Some(bid) = batch_item_id {
            target_ids.push(bid);
        }
        if let Some(br) = branch.as_deref() {
            target_ids.push(br);
        }
        if let Some(aid) = agent_id {
            target_ids.push(aid);
        }
        if let Some(iid) = invoke_id {
            target_ids.push(iid);
        }

        // Scoped keys first: `<ancestor>.<target_id>` and `<state>.<target_id>`
        for anc in std::iter::once(state).chain(ancestors.iter().map(String::as_str)) {
            for tid in &target_ids {
                candidates.push(StubKey::Scoped {
                    state: StateId::new(anc),
                    target_id: (*tid).to_owned(),
                });
            }
        }
        // Unscoped TargetId keys next
        for tid in &target_ids {
            candidates.push(StubKey::TargetId((*tid).to_owned()));
        }
        // Exact state key last
        candidates.push(StubKey::State(StateId::new(state)));

        let matched_key = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            candidates.into_iter().find(|k| guard.plans.contains_key(k))
        };

        let Some(key) = matched_key else {
            let detail = match &request {
                InvocationRequest::Mcp { server, tool, .. } => format!("{server}.{tool}"),
                InvocationRequest::Acp { agent_id, .. } => format!("agent `{agent_id}`"),
                InvocationRequest::Exec { cmd, .. } => cmd.join(" "),
                InvocationRequest::Http { method, url, .. } => format!("{method} {url}"),
                InvocationRequest::StateChart { chart_id, .. } => format!("statechart:{chart_id}"),
                InvocationRequest::Llm { model, .. } => format!("model `{model}`"),
                InvocationRequest::Decide { provider, .. } => format!("provider `{provider}`"),
            };
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.abort.is_none() {
                guard.abort = Some(ScenarioAbort::UnstubbedInvoke {
                    state: state.to_owned(),
                    kind: kind.as_str().to_owned(),
                    detail: detail.clone(),
                });
            }
            return Err(anyhow::Error::new(crate::engine::FatalAbort(format!(
                "unstubbed `{kind}` invoke in state `{state}` ({detail})"
            ))));
        };

        let outcome: StubResult = {
            let dynamic_slot = {
                let mut guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match guard.plans.get_mut(&key).unwrap() {
                    RuntimeStubState::Static(res) => Ok(res.clone()),
                    RuntimeStubState::Sequence {
                        queue,
                        last,
                        repeat_last,
                    } => {
                        if let Some(next) = queue.pop_front() {
                            Ok(next)
                        } else if *repeat_last
                            && let Some(l) = last
                        {
                            Ok(l.clone())
                        } else {
                            if guard.abort.is_none() {
                                guard.abort = Some(ScenarioAbort::StubExhausted {
                                    key: key.to_string(),
                                    state: state.to_owned(),
                                });
                            }
                            return Err(anyhow::Error::new(crate::engine::FatalAbort(format!(
                                "stub sequence `{key}` exhausted in state `{state}`"
                            ))));
                        }
                    }
                    RuntimeStubState::Dynamic {
                        callback_slot,
                        kind,
                    } => Err((*callback_slot, *kind)),
                }
            };

            match dynamic_slot {
                Ok(res) => res,
                Err((slot, expected_kind)) => {
                    match self.eval_dynamic_stub(slot, expected_kind, state, &request) {
                        Ok(res) => res,
                        Err(e) => {
                            let mut guard = self
                                .inner
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if guard.abort.is_none() {
                                guard.abort = Some(ScenarioAbort::DynamicStubError {
                                    key: key.to_string(),
                                    message: format!("{e:#}"),
                                });
                            }
                            return Err(anyhow::Error::new(crate::engine::FatalAbort(format!(
                                "dynamic stub `{key}` error: {e:#}"
                            ))));
                        }
                    }
                }
            }
        };

        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let seq = guard.recorded.len();
            guard.recorded.push(RecordedInvocation {
                seq,
                state: StateId::new(state),
                branch,
                invoke_id: invoke_id.map(str::to_owned),
                virtual_timestamp_ms: self.now_ms(),
                request,
                outcome: outcome.clone(),
            });
        }

        match outcome {
            Ok(payload) => Ok(payload),
            Err(err) => Err(anyhow::anyhow!("{}: {}", err.code, err.message)),
        }
    }

    fn eval_dynamic_stub(
        &self,
        callback_slot: usize,
        kind: InvokeKind,
        state: &str,
        request: &InvocationRequest,
    ) -> anyhow::Result<StubResult> {
        let cb = self
            .callbacks
            .get(callback_slot)
            .ok_or_else(|| anyhow::anyhow!("missing dynamic stub callback slot {callback_slot}"))?;

        with_active_type_registry(&self.chart.type_registry, || {
            Module::with_temp_heap(|module| {
                let req_val = alloc_invocation_struct(module.heap(), state, request);
                // SAFETY: `module.frozen_heap()` retains a reference to `cb.owner()` for `'v`.
                let fn_val = unsafe { cb.owned_frozen_value(module.frozen_heap()) }.to_value();
                let mut eval = Evaluator::new(&module);
                let out = eval
                    .eval_function(fn_val, &[req_val], &[])
                    .map_err(|e| anyhow::anyhow!("dynamic stub `respond` failed: {e:#}"))?;
                let json = out
                    .to_json_value()
                    .map_err(|e| anyhow::anyhow!("dynamic stub return value invalid: {e:#}"))?;
                parse_dynamic_stub_return(kind, json)
            })
        })
    }

    // -----------------------------------------------------------------------
    // Built-in Domain Adapters (Production-Faithful Output & Error Routing)
    // -----------------------------------------------------------------------

    fn handle_decide(
        &self,
        exec: &ExecCtx,
        _ctx: &JsonValue,
        input: &JsonValue,
    ) -> anyhow::Result<JsonValue> {
        let (state, invoke_id) = invoke_meta_from_exec(exec, "decide");
        let provider = input
            .get("provider")
            .and_then(|p| p.get("provider").and_then(JsonValue::as_str))
            .unwrap_or("decide")
            .to_owned();
        let model = input
            .get("provider")
            .and_then(|p| p.get("model").and_then(JsonValue::as_str))
            .unwrap_or("stub-model")
            .to_owned();
        let evidence = input
            .get("evidence")
            .and_then(JsonValue::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let questions_map = input.get("questions").and_then(JsonValue::as_object);
        let questions: Vec<String> = questions_map
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        let req = InvocationRequest::Decide {
            provider: provider.clone(),
            evidence,
            questions,
        };
        let payload = self.resolve_and_invoke(
            InvokeKind::Decide,
            &state,
            invoke_id.as_deref(),
            exec.invoke_meta().and_then(|m| m.branch_name.as_deref()),
            None,
            None,
            None,
            req,
        )?;
        let StubPayload::Decide(dec) = payload else {
            bail!("expected decide stub payload, got `{}`", payload.kind());
        };

        let mut answers_json = Map::new();
        if let Some(q_defs) = questions_map {
            for (q_name, q_def) in q_defs {
                let ans = dec.answers.get(q_name);
                answers_json.insert(q_name.clone(), build_decide_answer_json(q_def, ans));
            }
        } else {
            for (q_name, ans) in &dec.answers {
                answers_json.insert(
                    q_name.clone(),
                    build_decide_answer_json(&json!({}), Some(ans)),
                );
            }
        }

        Ok(json!({
            "provider": provider,
            "model": model,
            "wire_model": model,
            "returned_model": model,
            "request_id": "stub-req",
            "response_id": "stub-resp",
            "attempts": 1,
            "latency_ms": 0,
            "answers": JsonValue::Object(answers_json),
            "usage": {
                "input_tokens": 0,
                "output_tokens": 0,
                "total_tokens": 0,
                "cached_tokens": 0,
                "cache_write_tokens": 0,
                "reasoning_tokens": 0,
                "reported_cost_usd": 0.0,
            },
        }))
    }

    fn handle_llm(
        &self,
        exec: &ExecCtx,
        _ctx: &JsonValue,
        input: &JsonValue,
    ) -> anyhow::Result<JsonValue> {
        let (state, invoke_id) = invoke_meta_from_exec(exec, "llm");
        let model = input
            .get("model")
            .and_then(|m| {
                m.as_str()
                    .or_else(|| m.get("model").and_then(JsonValue::as_str))
            })
            .unwrap_or("stub-llm")
            .to_owned();
        let system = input
            .get("system")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let prompt = input
            .get("prompt")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let tools: Vec<String> = input
            .get("tools")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("name").and_then(JsonValue::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        exec.check_budget_before_invoke()?;

        let req = InvocationRequest::Llm {
            model: model.clone(),
            system,
            prompt,
            tools,
        };
        let payload = self.resolve_and_invoke(
            InvokeKind::Llm,
            &state,
            invoke_id.as_deref(),
            exec.invoke_meta().and_then(|m| m.branch_name.as_deref()),
            None,
            None,
            None,
            req,
        )?;
        let StubPayload::Llm(llm) = payload else {
            bail!("expected llm stub payload, got `{}`", payload.kind());
        };

        let tool_calls_json: Vec<JsonValue> = llm
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "name": tc.name,
                    "args": tc.args,
                })
            })
            .collect();

        let structured_val = llm.structured.clone().unwrap_or(JsonValue::Null);
        let text = if !llm.text.is_empty() {
            llm.text
        } else if !structured_val.is_null() {
            structured_val.to_string()
        } else {
            String::new()
        };

        let model_obj = input.get("model");
        let billing = crate::pricing::parse_billing_mode_value(
            model_obj.and_then(|m| m.get("billing")),
        );
        let pricing_override = crate::pricing::parse_model_pricing_value(
            model_obj.and_then(|m| m.get("pricing")),
        );
        let endpoint = model_obj
            .and_then(|m| m.get("endpoint"))
            .and_then(JsonValue::as_str);
        let token_usage = starness_ir::TokenUsage {
            input_tokens: llm.input_tokens,
            output_tokens: llm.output_tokens,
            cache_read_tokens: llm.cached_tokens,
            cache_write_tokens: llm.cache_write_tokens,
            reasoning_tokens: llm.reasoning_tokens,
            total_tokens: llm.input_tokens.saturating_add(llm.output_tokens),
        }
        .normalized();
        let resolved = crate::pricing::PricingService::global().resolve_cost(
            crate::pricing::DriverFamily::Llm,
            "stub",
            &model,
            endpoint,
            false,
            billing,
            pricing_override,
            llm.reported_cost_usd,
            &token_usage,
        );
        if !token_usage.is_zero() || llm.reported_cost_usd.is_some() {
            exec.report_usage(crate::usage::UsageSample {
                provider: "stub".to_owned(),
                model: model.clone(),
                billing: resolved.effective_billing,
                tokens: token_usage,
                metered_cost_usd: resolved.metered_cost_usd,
                equivalent_cost_usd: resolved.equivalent_cost_usd,
                cost_source: resolved.source,
            })?;
        }

        let mut msg_parts = Vec::new();
        if !text.is_empty() || llm.tool_calls.is_empty() {
            msg_parts.push(starness_ir::ContentPart::Text { text: text.clone() });
        }
        for tc in &llm.tool_calls {
            msg_parts.push(starness_ir::ContentPart::ToolCall {
                call_id: tc.id.clone(),
                name: tc.name.clone(),
                arguments: tc.args.clone(),
                thought_signatures: None,
            });
        }
        let canonical_msg = serde_json::to_value(starness_ir::CanonicalMessage {
            role: starness_ir::MessageRole::Assistant,
            parts: msg_parts,
        })
        .unwrap_or_else(|_| json!({ "role": "assistant", "parts": [] }));

        Ok(json!({
            "model": model,
            "provider": "stub",
            "text": text,
            "structured": structured_val,
            "reasoning": JsonValue::Null,
            "stop_reason": if tool_calls_json.is_empty() { "stop" } else { "tool_calls" },
            "tool_calls": tool_calls_json,
            "message": canonical_msg,
            "usage": {
                "prompt_tokens": token_usage.input_tokens,
                "completion_tokens": token_usage.output_tokens,
                "total_tokens": token_usage.total_tokens,
                "input_tokens": token_usage.input_tokens,
                "output_tokens": token_usage.output_tokens,
                "cached_tokens": token_usage.cache_read_tokens,
                "cache_write_tokens": token_usage.cache_write_tokens,
                "reasoning_tokens": token_usage.reasoning_tokens,
                "cost_usd": resolved.metered_cost_usd,
                "equivalent_cost_usd": resolved.equivalent_cost_usd,
                "cost_source": resolved.source,
                "billing": resolved.effective_billing,
            },
        }))
    }

    fn handle_acp(
        &self,
        exec: &ExecCtx,
        ctx: &JsonValue,
        input: &JsonValue,
    ) -> anyhow::Result<JsonValue> {
        let (state, invoke_id) = invoke_meta_from_exec(exec, "acp");
        let agent = input.get("agent").and_then(JsonValue::as_object);
        let agent_id = agent
            .and_then(|a| a.get("id"))
            .and_then(JsonValue::as_str)
            .unwrap_or("agent")
            .to_owned();
        let harness = agent
            .and_then(|a| a.get("command"))
            .and_then(JsonValue::as_str)
            .unwrap_or("acp")
            .to_owned();
        let protocol = agent
            .and_then(|a| a.get("protocol"))
            .and_then(JsonValue::as_str)
            .unwrap_or("ACP")
            .to_owned();
        let config = agent
            .and_then(|a| a.get("config"))
            .and_then(JsonValue::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let prompt = input
            .get("prompt")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();

        let tool_refs = input
            .get("tools")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_default();
        let mut compiled_tools: Vec<CompiledAgentTool> = Vec::new();
        let mut declared_tools = Vec::new();
        for item in &tool_refs {
            if let Some(tool_idx) = item.as_u64().and_then(|n| usize::try_from(n).ok())
                && let Some(t) = self.chart.tools.get(tool_idx)
            {
                declared_tools.push(t.name().to_owned());
                compiled_tools.push(t.clone());
            }
        }

        let req = InvocationRequest::Acp {
            agent_id: agent_id.clone(),
            harness,
            protocol,
            config,
            prompt,
            declared_tools,
        };
        let payload = self.resolve_and_invoke(
            InvokeKind::Acp,
            &state,
            invoke_id.as_deref(),
            exec.invoke_meta().and_then(|m| m.branch_name.as_deref()),
            Some(&agent_id),
            None,
            None,
            req,
        )?;
        let StubPayload::Acp(acp) = payload else {
            bail!("expected acp stub payload, got `{}`", payload.kind());
        };

        // Run production artifact validation & `required = True` gate!
        let runtime_scope = ToolRuntimeScope {
            tools: Arc::new(self.chart.tools.clone()),
            type_registry: Arc::new(self.chart.type_registry.clone()),
            context_record_type: self.chart.context_record_type.clone(),
            ctx_snapshot: ctx.clone(),
        };

        let mut artifacts_out = Map::new();
        let mut missing_required: Vec<String> = Vec::new();

        for tool in &compiled_tools {
            if let CompiledAgentTool::Artifact {
                name,
                shape,
                schema_ctor,
                mode,
                required,
                validate,
                ..
            } = tool
            {
                match acp.artifacts.get(name) {
                    Some(raw_val) => match mode {
                        ArtifactMode::Append => {
                            let items: Vec<&JsonValue> = match raw_val.as_array() {
                                Some(arr) => arr.iter().collect(),
                                None => vec![raw_val],
                            };
                            let mut validated_items = Vec::with_capacity(items.len());
                            for item in items {
                                let v = eval_and_validate_artifact(
                                    name,
                                    shape,
                                    schema_ctor,
                                    validate.as_ref(),
                                    item,
                                    &runtime_scope,
                                )
                                .with_context(|| format!("artifact `{name}` failed validation"))?;
                                validated_items.push(v);
                            }
                            artifacts_out.insert(name.clone(), JsonValue::Array(validated_items));
                        }
                        ArtifactMode::Replace | ArtifactMode::Once => {
                            let v = eval_and_validate_artifact(
                                name,
                                shape,
                                schema_ctor,
                                validate.as_ref(),
                                raw_val,
                                &runtime_scope,
                            )
                            .with_context(|| format!("artifact `{name}` failed validation"))?;
                            artifacts_out.insert(name.clone(), v);
                        }
                    },
                    None => {
                        if *required {
                            missing_required.push(format!("`{name}`"));
                        } else if *mode == ArtifactMode::Append {
                            artifacts_out.insert(name.clone(), JsonValue::Array(Vec::new()));
                        }
                    }
                }
            }
        }

        if !missing_required.is_empty() {
            bail!(
                "agent `{agent_id}` finished without submitting required artifact tool(s): {}",
                missing_required.join(", ")
            );
        }

        // Preserve any extra artifacts when no tools were declared (e.g. untyped mocks).
        for (k, v) in &acp.artifacts {
            artifacts_out.entry(k.clone()).or_insert_with(|| v.clone());
        }

        Ok(json!({
            "session_id": "stub-session",
            "stop_reason": "end_turn",
            "text": acp.text,
            "result": {},
            "artifacts": JsonValue::Object(artifacts_out),
        }))
    }

    fn handle_exec(
        &self,
        exec: &ExecCtx,
        _ctx: &JsonValue,
        input: &JsonValue,
        batch_item_id: Option<&str>,
    ) -> anyhow::Result<JsonValue> {
        let (state, invoke_id) = invoke_meta_from_exec(exec, "exec");
        let (cmd, cwd, env_keys, check) = if let Some(arr) = input.as_array() {
            let cmd = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            (cmd, None, Vec::new(), true)
        } else if let Some(obj) = input.as_object() {
            let cmd = obj
                .get("cmd")
                .and_then(JsonValue::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let cwd = obj.get("cwd").and_then(JsonValue::as_str).map(str::to_owned);
            let mut env_keys: Vec<String> = obj
                .get("env")
                .and_then(JsonValue::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            env_keys.sort();
            let check = obj.get("check").and_then(JsonValue::as_bool).unwrap_or(true);
            (cmd, cwd, env_keys, check)
        } else {
            (Vec::new(), None, Vec::new(), true)
        };

        let program = cmd.first().cloned().unwrap_or_else(|| "cmd".to_owned());
        let req = InvocationRequest::Exec { cmd, cwd, env_keys };
        let payload = self.resolve_and_invoke(
            InvokeKind::Exec,
            &state,
            invoke_id.as_deref(),
            exec.invoke_meta().and_then(|m| m.branch_name.as_deref()),
            None,
            batch_item_id,
            None,
            req,
        )?;
        let StubPayload::Exec(exec) = payload else {
            bail!("expected exec stub payload, got `{}`", payload.kind());
        };

        if check && exec.exit_code != 0 {
            let detail = if !exec.stderr.trim().is_empty() {
                exec.stderr.trim()
            } else {
                exec.stdout.trim()
            };
            bail!(
                "command `{program}` exited with code {}: {detail}",
                exec.exit_code
            );
        }

        Ok(json!({
            "code": exec.exit_code,
            "stdout": exec.stdout,
            "stderr": exec.stderr,
        }))
    }

    fn handle_mcp(
        &self,
        exec: &ExecCtx,
        _ctx: &JsonValue,
        input: &JsonValue,
        batch_item_id: Option<&str>,
    ) -> anyhow::Result<JsonValue> {
        let (state, invoke_id) = invoke_meta_from_exec(exec, "mcp");
        let server = input
            .get("server")
            .and_then(|s| s.get("id").and_then(JsonValue::as_str))
            .unwrap_or("mcp")
            .to_owned();
        let tool = input
            .get("tool")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let args: BTreeMap<String, JsonValue> = input
            .get("arguments")
            .and_then(JsonValue::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), redact_secrets_json(v))).collect())
            .unwrap_or_default();

        let req = InvocationRequest::Mcp {
            server: server.clone(),
            tool: tool.clone(),
            args,
        };
        let payload = self.resolve_and_invoke(
            InvokeKind::Mcp,
            &state,
            invoke_id.as_deref(),
            exec.invoke_meta().and_then(|m| m.branch_name.as_deref()),
            None,
            batch_item_id,
            Some((&server, &tool)),
            req,
        )?;
        let StubPayload::Mcp(mcp) = payload else {
            bail!("expected mcp stub payload, got `{}`", payload.kind());
        };

        let text = match &mcp.result {
            JsonValue::String(s) => s.clone(),
            other => other.to_string(),
        };

        Ok(json!({
            "tool": tool,
            "is_error": mcp.is_error,
            "text": text,
            "data": mcp.result,
            "content": [{ "type": "text", "text": text }],
            "structured_content": mcp.result,
        }))
    }

    fn handle_http(
        &self,
        exec: &ExecCtx,
        _ctx: &JsonValue,
        input: &JsonValue,
        batch_item_id: Option<&str>,
    ) -> anyhow::Result<JsonValue> {
        let (state, invoke_id) = invoke_meta_from_exec(exec, "http");
        let method = input
            .get("method")
            .and_then(JsonValue::as_str)
            .unwrap_or("GET")
            .to_owned();
        let url = input
            .get("url")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let headers: BTreeMap<String, String> = input
            .get("headers")
            .and_then(JsonValue::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), redact_header_value(v)))
                    .collect()
            })
            .unwrap_or_default();
        let body = input
            .get("body")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let json_payload = input
            .get("json")
            .filter(|v| !v.is_null())
            .map(redact_secrets_json);

        let req = InvocationRequest::Http {
            method,
            url,
            headers,
            body,
            json: json_payload,
        };
        let payload = self.resolve_and_invoke(
            InvokeKind::Http,
            &state,
            invoke_id.as_deref(),
            exec.invoke_meta().and_then(|m| m.branch_name.as_deref()),
            None,
            batch_item_id,
            None,
            req,
        )?;
        let StubPayload::Http(http) = payload else {
            bail!("expected http stub payload, got `{}`", payload.kind());
        };

        let ok = (200..300).contains(&http.status);
        let body_val = if let Some(j) = http.json {
            j
        } else if http.body.is_empty() {
            JsonValue::Null
        } else {
            serde_json::from_str::<JsonValue>(&http.body)
                .unwrap_or_else(|_| JsonValue::String(http.body))
        };

        Ok(json!({
            "status": http.status,
            "ok": ok,
            "headers": http.headers,
            "body": body_val,
        }))
    }

    fn handle_statechart(
        &self,
        exec: &ExecCtx,
        _ctx: &JsonValue,
        input: &JsonValue,
        batch_item_id: Option<&str>,
    ) -> anyhow::Result<JsonValue> {
        let (state, invoke_id) = invoke_meta_from_exec(exec, "statechart");
        let chart_slot = input
            .get("chart")
            .and_then(JsonValue::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let ref_id = input
            .get(INVOKE_STATECHART_REF_KEY)
            .and_then(JsonValue::as_str);
        let slot_label = chart_slot.map(|i| format!("#{i}"));
        let chart_id = ref_id
            .or(slot_label.as_deref())
            .unwrap_or("statechart")
            .to_owned();
        let child_input = input
            .get("input")
            .map(redact_secrets_json)
            .unwrap_or(JsonValue::Null);

        let req = InvocationRequest::StateChart {
            chart_id: chart_id.clone(),
            input: child_input.clone(),
        };
        let payload = self.resolve_and_invoke(
            InvokeKind::StateChart,
            &state,
            invoke_id.as_deref(),
            exec.invoke_meta().and_then(|m| m.branch_name.as_deref()),
            None,
            batch_item_id,
            None,
            req,
        )?;
        let StubPayload::StateChart(st) = payload else {
            bail!("expected statechart stub payload, got `{}`", payload.kind());
        };

        if st.real_statechart {
            let child_chart_arc = chart_slot
                .and_then(|idx| self.chart.child_charts.get(idx).and_then(Option::as_ref))
                .or_else(|| ref_id.and_then(|k| self.chart.child_charts_by_id.get(k)))
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "stub_statechart(real_statechart = True): child statechart `{chart_id}` not found"
                    )
                })?;

            let mut child_stubs_map: BTreeMap<StubKey, StubSpec> = BTreeMap::new();
            for s in st.child_stubs {
                child_stubs_map.insert(s.key.clone(), s);
            }
            let child_invoker = Arc::new(StubInvoker::new(
                (*child_chart_arc).clone(),
                child_stubs_map,
                self.callbacks.clone(),
            ));
            let mut child_callbacks = build_stubbed_callbacks(&child_invoker);
            if let Some(budget_val) = input.get("budget")
                && !budget_val.is_null()
            {
                let call_budget: BudgetOverride = serde_json::from_value(budget_val.clone())
                    .context("invalid `budget` on invoke_statechart")?;
                child_callbacks = child_callbacks.with_budget_override(call_budget);
            }

            let parent_ref = exec
                .trace_hub()
                .zip(exec.invoke_meta())
                .map(|(hub, meta)| (hub, meta.invoke_id.as_str()));
            let started = std::time::Instant::now();
            let runner = StarnessSyncRunner::start_with_parent_clock_and_input(
                &child_chart_arc,
                child_callbacks,
                parent_ref,
                Arc::clone(exec.clock()),
                None,
                Some(&child_input),
            )
            .map_err(|e| anyhow::anyhow!("child statechart `{chart_id}` failed: {e}"))?;

            if let Some(abort) = child_invoker.take_abort() {
                bail!("child statechart `{chart_id}` aborted: {abort:?}");
            }
            let final_state = runner
                .active_states()
                .first()
                .cloned()
                .unwrap_or_else(|| "done".to_owned());
            let final_ctx = runner.context().clone();
            let evaluated_output = runner.output().clone();
            let usage_report = runner.trace_hub().usage_tracker().report();
            let duration_ms = started.elapsed().as_millis() as u64;
            return Ok(json!({
                "statechart": child_chart_arc.ir.id,
                "final_state": final_state,
                "output": evaluated_output,
                "context": final_ctx,
                "usage": usage_report,
                "duration_ms": duration_ms,
            }));
        }

        let child_tracker = crate::usage::UsageTracker::new(None);
        if let Some(u) = st.usage {
            let input_tokens = u.input_tokens;
            let output_tokens = u.output_tokens;
            let total_tokens = input_tokens.saturating_add(output_tokens);
            let sample = crate::usage::UsageSample {
                provider: "statechart".to_owned(),
                model: chart_id.clone(),
                billing: starness_ir::ResolvedBilling::Api,
                tokens: starness_ir::TokenUsage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens: u.cached_tokens,
                    cache_write_tokens: u.cache_write_tokens,
                    reasoning_tokens: u.reasoning_tokens,
                    total_tokens,
                },
                metered_cost_usd: u.reported_cost_usd,
                equivalent_cost_usd: None,
                cost_source: starness_ir::CostSource::ProviderReported,
            };
            child_tracker.record("stub_statechart", &st.final_state, "statechart", sample.clone());
            exec.report_usage(sample)?;
        }

        Ok(json!({
            "statechart": chart_id,
            "final_state": st.final_state,
            "output": st.output,
            "context": st.context.unwrap_or_else(|| json!({})),
            "usage": child_tracker.report(),
            "duration_ms": 0_u64,
        }))
    }

    fn handle_batch(
        &self,
        exec: &ExecCtx,
        ctx: &JsonValue,
        input: &JsonValue,
    ) -> anyhow::Result<JsonValue> {
        let raw_items = input
            .get("items")
            .and_then(JsonValue::as_array)
            .context("invoke_all input missing `items` array")?;

        let mut results = Vec::with_capacity(raw_items.len());
        let mut ok_count = 0usize;
        let mut err_count = 0usize;

        for (idx, raw) in raw_items.iter().enumerate() {
            let item_obj = raw
                .as_object()
                .with_context(|| format!("invoke_all item #{idx} must be a dict"))?;
            let id = item_obj
                .get("id")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("item_{idx}"));
            let spec = item_obj
                .get("spec")
                .cloned()
                .with_context(|| format!("invoke_all item `{id}` missing `spec`"))?;
            let kind = item_obj
                .get("kind")
                .and_then(JsonValue::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_else(|| {
                    if spec.get("cmd").is_some() {
                        "exec".to_owned()
                    } else if spec.get("url").is_some() {
                        "http".to_owned()
                    } else if spec.get(INVOKE_STATECHART_REF_KEY).is_some()
                        || spec.get("chart").is_some_and(JsonValue::is_u64)
                    {
                        "statechart".to_owned()
                    } else {
                        "mcp".to_owned()
                    }
                });

            let res = match kind.as_str() {
                "exec" => self.handle_exec(exec, ctx, &spec, Some(&id)),
                "http" => self.handle_http(exec, ctx, &spec, Some(&id)),
                "mcp" => self.handle_mcp(exec, ctx, &spec, Some(&id)),
                "statechart" => self.handle_statechart(exec, ctx, &spec, Some(&id)),
                other => Err(anyhow::anyhow!("unsupported batch item kind `{other}`")),
            };

            // Propagate hard test-harness aborts (UnstubbedInvoke / StubExhausted) immediately.
            if self.take_abort().is_some() {
                return res;
            }

            match res {
                Ok(output) => {
                    ok_count += 1;
                    results.push(json!({
                        "id": id,
                        "kind": kind,
                        "ok": true,
                        "output": output,
                        "error": JsonValue::Null,
                    }));
                }
                Err(err) => {
                    err_count += 1;
                    results.push(json!({
                        "id": id,
                        "kind": kind,
                        "ok": false,
                        "output": JsonValue::Null,
                        "error": format!("{err:#}"),
                    }));
                }
            }
        }

        Ok(json!({
            "results": results,
            "ok_count": ok_count,
            "error_count": err_count,
            "all_ok": err_count == 0,
        }))
    }
}

impl EffectDriver for StubInvoker {
    fn execute_sync(
        &self,
        service: BuiltinService,
        exec: &ExecCtx,
        ctx: &JsonValue,
        input: &JsonValue,
    ) -> Option<anyhow::Result<JsonValue>> {
        Some(match service {
            BuiltinService::Decide => self.handle_decide(exec, ctx, input),
            BuiltinService::Llm => self.handle_llm(exec, ctx, input),
            BuiltinService::Acp => self.handle_acp(exec, ctx, input),
            BuiltinService::Exec => self.handle_exec(exec, ctx, input, None),
            BuiltinService::Mcp => self.handle_mcp(exec, ctx, input, None),
            BuiltinService::Http => self.handle_http(exec, ctx, input, None),
            BuiltinService::Batch => self.handle_batch(exec, ctx, input),
            BuiltinService::Statechart => self.handle_statechart(exec, ctx, input, None),
            BuiltinService::Clock => crate::builtins::clock::execute_clock(exec, ctx, input),
        })
    }

    fn execute_async<'a>(
        &'a self,
        service: BuiltinService,
        exec: ExecCtx,
        ctx: JsonValue,
        input: JsonValue,
    ) -> EffectFuture<'a> {
        let res = self
            .execute_sync(service, &exec, &ctx, &input)
            .expect("StubInvoker supports synchronous dispatch for all built-in services");
        Box::pin(async move { res })
    }
}

fn invoke_meta_from_exec(exec: &ExecCtx, fallback_state: &str) -> (String, Option<String>) {
    match exec.invoke_meta() {
        Some(meta) => (meta.state.clone(), Some(meta.invoke_id.clone())),
        None => (fallback_state.to_owned(), None),
    }
}

fn collect_parent_map(
    parent: Option<&str>,
    states: &indexmap::IndexMap<StateId, StateNodeDef>,
    out: &mut HashMap<String, String>,
) {
    for (sid, node) in states {
        let s = sid.as_str().to_owned();
        if let Some(p) = parent {
            out.insert(s.clone(), p.to_owned());
        }
        if let Some(ch) = node.children() {
            collect_parent_map(Some(&s), ch, out);
        }
    }
}

fn redact_header_value(val: &JsonValue) -> String {
    if let Some(obj) = val.as_object()
        && let Some(sec) = obj.get(SECRET_MARKER_KEY)
    {
        let name = sec.get("name").and_then(JsonValue::as_str).unwrap_or("SECRET");
        return format!("<secret:{name}>");
    }
    val.as_str().map(str::to_owned).unwrap_or_else(|| val.to_string())
}

fn redact_secrets_json(val: &JsonValue) -> JsonValue {
    match val {
        JsonValue::Object(map) => {
            if let Some(sec) = map.get(SECRET_MARKER_KEY) {
                let name = sec.get("name").and_then(JsonValue::as_str).unwrap_or("SECRET");
                return JsonValue::String(format!("<secret:{name}>"));
            }
            JsonValue::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), redact_secrets_json(v)))
                    .collect(),
            )
        }
        JsonValue::Array(arr) => JsonValue::Array(arr.iter().map(redact_secrets_json).collect()),
        other => other.clone(),
    }
}

fn build_decide_answer_json(q_def: &JsonValue, ans: Option<&DecisionAnswerVal>) -> JsonValue {
    let q_kind = q_def.get("kind").and_then(JsonValue::as_str).unwrap_or("noul");
    let threshold = q_def
        .get("threshold")
        .and_then(JsonValue::as_f64)
        .unwrap_or(0.5);

    let Some(ans) = ans else {
        return json!({
            "kind": q_kind,
            "refused": true,
            "threshold": threshold,
            "value": JsonValue::Null,
            "selected": JsonValue::Null,
            "level": JsonValue::Null,
            "score": JsonValue::Null,
            "normalized_score": JsonValue::Null,
            "probability": JsonValue::Null,
            "probabilities": JsonValue::Null,
            "confidence": JsonValue::Null,
        });
    };

    if ans.refused {
        return json!({
            "kind": q_kind,
            "refused": true,
            "threshold": threshold,
            "value": JsonValue::Null,
            "selected": JsonValue::Null,
            "level": JsonValue::Null,
            "score": JsonValue::Null,
            "normalized_score": JsonValue::Null,
            "probability": JsonValue::Null,
            "probabilities": JsonValue::Null,
            "confidence": JsonValue::Null,
        });
    }

    match q_kind {
        "noul" => {
            let is_yes = match &ans.answer {
                JsonValue::Bool(b) => *b,
                JsonValue::String(s) => matches!(s.to_ascii_lowercase().as_str(), "yes" | "true"),
                _ => false,
            };
            let p_yes = if is_yes { ans.prob } else { (1.0 - ans.prob).clamp(0.0, 1.0) };
            let value = p_yes >= threshold;
            json!({
                "kind": "noul",
                "refused": false,
                "value": value,
                "threshold": threshold,
                "probability": p_yes,
                "probabilities": {
                    "yes": p_yes,
                    "no": (1.0 - p_yes).clamp(0.0, 1.0),
                },
                "selected": JsonValue::Null,
                "level": JsonValue::Null,
                "score": JsonValue::Null,
                "normalized_score": JsonValue::Null,
                "confidence": ans.confidence,
                "rationale": ans.rationale,
            })
        }
        "choice" => {
            let sel = ans.answer.as_str().unwrap_or("").to_owned();
            let mut probs = Map::new();
            probs.insert(sel.clone(), json!(ans.prob));
            json!({
                "kind": "choice",
                "refused": false,
                "value": sel,
                "selected": sel,
                "probability": ans.prob,
                "probabilities": JsonValue::Object(probs),
                "confidence": ans.confidence.unwrap_or(ans.prob),
                "level": JsonValue::Null,
                "score": JsonValue::Null,
                "normalized_score": JsonValue::Null,
                "rationale": ans.rationale,
            })
        }
        "score" => {
            let levels: Vec<String> = q_def
                .get("levels")
                .and_then(JsonValue::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|l| l.as_array()?.first()?.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let max_idx = levels.len().saturating_sub(1);
            let (raw_score, level_name) = if let Some(n) = ans.answer.as_f64() {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let nearest = (n.round() as usize).min(max_idx);
                (n, levels.get(nearest).cloned())
            } else if let Some(s) = ans.answer.as_str() {
                let idx = levels.iter().position(|l| l == s).unwrap_or(0);
                #[allow(clippy::cast_precision_loss)]
                (idx as f64, Some(s.to_owned()))
            } else {
                (0.0, levels.first().cloned())
            };
            #[allow(clippy::cast_precision_loss)]
            let denom = max_idx.max(1) as f64;
            let normalized = (raw_score / denom).clamp(0.0, 1.0);
            json!({
                "kind": "score",
                "refused": false,
                "value": level_name,
                "level": level_name,
                "score": raw_score,
                "normalized_score": normalized,
                "probability": ans.prob,
                "probabilities": JsonValue::Null,
                "confidence": ans.confidence.unwrap_or(ans.prob),
                "selected": JsonValue::Null,
                "rationale": ans.rationale,
            })
        }
        _ => json!({
            "kind": q_kind,
            "refused": false,
            "value": ans.answer,
            "probability": ans.prob,
            "confidence": ans.confidence,
        }),
    }
}

fn parse_dynamic_stub_return(kind: InvokeKind, json: JsonValue) -> anyhow::Result<StubResult> {
    if let Some(obj) = json.as_object()
        && let Some(err_val) = obj.get("error").filter(|v| !v.is_null())
    {
        return Ok(Err(StubError {
            code: "STUB_ERROR".to_owned(),
            message: err_val
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| err_val.to_string()),
            details: Some(err_val.clone()),
        }));
    }

    let payload = match kind {
        InvokeKind::Decide => {
            let mut answers = BTreeMap::new();
            let src = json.get("answers").unwrap_or(&json);
            if let Some(obj) = src.as_object() {
                for (k, v) in obj {
                    let ans = if let Some(d) = v.as_object()
                        && d.contains_key("__decision_answer")
                    {
                        DecisionAnswerVal {
                            answer: d.get("answer").cloned().unwrap_or(JsonValue::Null),
                            prob: d.get("prob").and_then(JsonValue::as_f64).unwrap_or(1.0),
                            rationale: d
                                .get("rationale")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            refused: d.get("refused").and_then(JsonValue::as_bool).unwrap_or(false),
                            confidence: d.get("confidence").and_then(JsonValue::as_f64),
                        }
                    } else {
                        DecisionAnswerVal {
                            answer: v.clone(),
                            prob: 1.0,
                            rationale: String::new(),
                            refused: false,
                            confidence: None,
                        }
                    };
                    answers.insert(k.clone(), ans);
                }
            }
            StubPayload::Decide(DecideStubOutput { answers })
        }
        InvokeKind::Llm => {
            if let Some(s) = json.as_str() {
                StubPayload::Llm(LlmStubOutput {
                    text: s.to_owned(),
                    structured: None,
                    tool_calls: Vec::new(),
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    reported_cost_usd: None,
                })
            } else if let Some(obj) = json.as_object()
                && (obj.contains_key("text")
                    || obj.contains_key("output")
                    || obj.contains_key("tool_calls"))
            {
                let text = obj
                    .get("text")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned();
                let structured = obj.get("output").filter(|v| !v.is_null()).cloned();
                let tool_calls = obj
                    .get("tool_calls")
                    .and_then(JsonValue::as_array)
                    .map(|arr| {
                        arr.iter()
                            .enumerate()
                            .filter_map(|(i, item)| {
                                let o = item.as_object()?;
                                Some(ToolCallVal {
                                    id: o
                                        .get("id")
                                        .and_then(JsonValue::as_str)
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| format!("call_{i}")),
                                    name: o.get("name")?.as_str()?.to_owned(),
                                    args: o
                                        .get("args")
                                        .or_else(|| o.get("arguments"))
                                        .cloned()
                                        .unwrap_or_else(|| json!({})),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                StubPayload::Llm(LlmStubOutput {
                    text,
                    structured,
                    tool_calls,
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    reported_cost_usd: None,
                })
            } else {
                StubPayload::Llm(LlmStubOutput {
                    text: String::new(),
                    structured: Some(json),
                    tool_calls: Vec::new(),
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    reported_cost_usd: None,
                })
            }
        }
        InvokeKind::Acp => {
            let text = json
                .get("text")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned();
            let artifacts = json
                .get("artifacts")
                .and_then(JsonValue::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            StubPayload::Acp(AcpStubOutput {
                text,
                artifacts,
                usage: None,
            })
        }
        InvokeKind::Exec => {
            let exit_code = json
                .get("exit_code")
                .or_else(|| json.get("code"))
                .and_then(JsonValue::as_i64)
                .unwrap_or(0) as i32;
            let stdout = json
                .get("stdout")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned();
            let stderr = json
                .get("stderr")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned();
            StubPayload::Exec(ExecStubOutput {
                exit_code,
                stdout,
                stderr,
            })
        }
        InvokeKind::Mcp => {
            if let Some(obj) = json.as_object()
                && (obj.contains_key("result") || obj.contains_key("is_error"))
            {
                StubPayload::Mcp(McpStubOutput {
                    result: obj.get("result").cloned().unwrap_or_else(|| json!({})),
                    is_error: obj
                        .get("is_error")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false),
                })
            } else {
                StubPayload::Mcp(McpStubOutput {
                    result: json,
                    is_error: false,
                })
            }
        }
        InvokeKind::Http => {
            let status = json
                .get("status")
                .and_then(JsonValue::as_u64)
                .unwrap_or(200) as u16;
            let headers = json
                .get("headers")
                .and_then(JsonValue::as_object)
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            let body = json
                .get("body")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned();
            let json_val = json.get("json").filter(|v| !v.is_null()).cloned();
            StubPayload::Http(HttpStubOutput {
                status,
                headers,
                body,
                json: json_val,
            })
        }
        InvokeKind::StateChart => {
            let final_state = json
                .get("final_state")
                .and_then(JsonValue::as_str)
                .unwrap_or("done")
                .to_owned();
            let output = json.get("output").cloned().unwrap_or(JsonValue::Null);
            let context = json.get("context").filter(|v| !v.is_null()).cloned();
            StubPayload::StateChart(StateChartStubOutput {
                final_state,
                output,
                context,
                usage: None,
                real_statechart: false,
                child_stubs: Vec::new(),
            })
        }
    };

    Ok(Ok(payload))
}

fn alloc_invocation_struct<'v>(
    heap: Heap<'v>,
    state: &str,
    request: &InvocationRequest,
) -> StarlarkValue<'v> {
    let kind = heap.alloc_str(request.kind_str()).to_value();
    let st = heap.alloc_str(state).to_value();

    match request {
        InvocationRequest::Decide {
            provider,
            evidence,
            questions,
        } => heap.alloc(AllocStruct([
            ("kind", kind),
            ("state", st),
            ("provider", heap.alloc_str(provider).to_value()),
            ("evidence", alloc_plain_json(&json!(evidence), heap)),
            ("questions", alloc_plain_json(&json!(questions), heap)),
        ])),
        InvocationRequest::Llm {
            model,
            system,
            prompt,
            tools,
        } => heap.alloc(AllocStruct([
            ("kind", kind),
            ("state", st),
            ("model", heap.alloc_str(model).to_value()),
            (
                "system",
                heap.alloc_str(system.as_deref().unwrap_or("")).to_value(),
            ),
            ("prompt", heap.alloc_str(prompt).to_value()),
            ("tools", alloc_plain_json(&json!(tools), heap)),
        ])),
        InvocationRequest::Acp {
            agent_id,
            harness,
            protocol,
            config,
            prompt,
            declared_tools,
        } => heap.alloc(AllocStruct([
            ("kind", kind),
            ("state", st),
            ("agent_id", heap.alloc_str(agent_id).to_value()),
            ("harness", heap.alloc_str(harness).to_value()),
            ("protocol", heap.alloc_str(protocol).to_value()),
            ("config", alloc_plain_json(&json!(config), heap)),
            ("prompt", heap.alloc_str(prompt).to_value()),
            ("tools", alloc_plain_json(&json!(declared_tools), heap)),
        ])),
        InvocationRequest::Exec { cmd, cwd, env_keys } => heap.alloc(AllocStruct([
            ("kind", kind),
            ("state", st),
            ("cmd", alloc_plain_json(&json!(cmd), heap)),
            (
                "cwd",
                match cwd {
                    Some(c) => heap.alloc_str(c).to_value(),
                    None => StarlarkValue::new_none(),
                },
            ),
            ("env_keys", alloc_plain_json(&json!(env_keys), heap)),
        ])),
        InvocationRequest::Mcp { server, tool, args } => heap.alloc(AllocStruct([
            ("kind", kind),
            ("state", st),
            ("server", heap.alloc_str(server).to_value()),
            ("tool", heap.alloc_str(tool).to_value()),
            ("args", alloc_plain_json(&json!(args), heap)),
        ])),
        InvocationRequest::Http {
            method,
            url,
            headers,
            body,
            json: json_body,
        } => heap.alloc(AllocStruct([
            ("kind", kind),
            ("state", st),
            ("method", heap.alloc_str(method).to_value()),
            ("url", heap.alloc_str(url).to_value()),
            ("headers", alloc_plain_json(&json!(headers), heap)),
            (
                "body",
                heap.alloc_str(body.as_deref().unwrap_or("")).to_value(),
            ),
            (
                "json",
                match json_body {
                    Some(j) => alloc_plain_json(j, heap),
                    None => StarlarkValue::new_none(),
                },
            ),
        ])),
        InvocationRequest::StateChart { chart_id, input } => heap.alloc(AllocStruct([
            ("kind", kind),
            ("state", st),
            ("chart_id", heap.alloc_str(chart_id).to_value()),
            ("input", alloc_plain_json(input, heap)),
        ])),
    }
}

/// Runs a single [`ScenarioSpec`] against [`CompiledTestSuite`] deterministically.
pub fn run_scenario(suite: &CompiledTestSuite, scenario: &ScenarioSpec) -> ScenarioReport {
    let started = Instant::now();
    let mut failures = Vec::new();

    // Clone chart and apply scenario context overrides (or initialize via `input` factory).
    let mut chart = suite.chart.clone();
    if chart.context_init_callable.is_some() || chart.input_record_type.is_some() {
        let scenario_input = if scenario.context_overrides.is_empty() {
            None
        } else {
            let map: serde_json::Map<String, JsonValue> = scenario
                .context_overrides
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Some(JsonValue::Object(map))
        };
        match crate::eval_initial_context_for_input(&chart, scenario_input.as_ref()) {
            Ok(ctx) => chart.ir.context = ctx,
            Err(e) => {
                failures.push(format!("failed to initialize statechart context: {e:#}"));
                return ScenarioReport {
                    name: scenario.name.clone(),
                    passed: false,
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    transitions: 0,
                    final_states: Vec::new(),
                    terminal: false,
                    failures,
                    invocations: Vec::new(),
                };
            }
        }
    } else if !scenario.context_overrides.is_empty()
        && let Some(obj) = chart.ir.context.as_object_mut()
    {
        for (k, v) in &scenario.context_overrides {
            obj.insert(k.clone(), v.clone());
        }
    }

    // Merge suite-level base stubs with scenario-level overrides (scenario wins by StubKey).
    let mut merged_stubs = suite.base_stubs.clone();
    for (k, v) in &scenario.stubs {
        merged_stubs.insert(k.clone(), v.clone());
    }

    let invoker = Arc::new(StubInvoker::new(
        chart.clone(),
        merged_stubs,
        suite.callbacks.clone(),
    ));

    let callbacks = build_stubbed_callbacks(&invoker);

    let mut runner = match StarnessSyncRunner::start(&chart, callbacks) {
        Ok(r) => r,
        Err(e) => {
            failures.push(format!("failed to start statechart: {e}"));
            return ScenarioReport {
                name: scenario.name.clone(),
                passed: false,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                transitions: 0,
                final_states: Vec::new(),
                terminal: false,
                failures,
                invocations: invoker.recorded(),
            };
        }
    };

    let check_abort_and_budget = |runner: &StarnessSyncRunner, failures: &mut Vec<String>| -> bool {
        if let Some(abort) = invoker.take_abort() {
            match abort {
                ScenarioAbort::UnstubbedInvoke {
                    state,
                    kind,
                    detail,
                } => failures.push(format!(
                    "unstubbed `{kind}` invoke in state `{state}` ({detail})"
                )),
                ScenarioAbort::StubExhausted { key, state } => failures.push(format!(
                    "stub_sequence `{key}` exhausted in state `{state}`"
                )),
                ScenarioAbort::DynamicStubError { key, message } => {
                    failures.push(format!("dynamic stub `{key}` error: {message}"))
                }
            }
            return true;
        }
        let transitions = count_transitions(runner);
        if transitions > scenario.max_transitions {
            failures.push(format!(
                "exceeded max_transitions ({transitions} > {})",
                scenario.max_transitions
            ));
            return true;
        }
        false
    };

    let mut aborted = check_abort_and_budget(&runner, &mut failures);

    if !aborted {
        for (step_idx, step) in scenario.steps.iter().enumerate() {
            match step {
                ScenarioStep::SendEvent { event, payload } => {
                    if let Err(e) = runner.send_with_payload(event, payload.clone()) {
                        failures.push(format!("step #{step_idx} send_event(`{event}`): {e}"));
                        aborted = true;
                        break;
                    }
                }
                ScenarioStep::AdvanceTimeMs(ms) => {
                    invoker.advance_clock(*ms);
                    if let Err(e) = runner.advance_ms(*ms as f64) {
                        failures.push(format!("step #{step_idx} advance_time({ms}ms): {e}"));
                        aborted = true;
                        break;
                    }
                }
                ScenarioStep::AssertActiveStates(expected) => {
                    for sid in expected {
                        if !runner.is_in(sid.as_str()) {
                            failures.push(format!(
                                "step #{step_idx} assert_state: expected `{sid}` to be active, actual active states: [{}]",
                                runner.active_states().join(", ")
                            ));
                        }
                    }
                }
            }

            if check_abort_and_budget(&runner, &mut failures) {
                aborted = true;
                break;
            }
        }
    }

    let recorded = invoker.recorded();
    let visited = collect_visited_states(&runner, &chart.ir);
    let transitions = count_transitions(&runner);

    if !aborted {
        for exp in &scenario.expectations {
            evaluate_expectation(
                exp,
                &runner,
                &chart,
                &suite.callbacks,
                &visited,
                &recorded,
                &invoker,
                &mut failures,
            );
        }
    }

    ScenarioReport {
        name: scenario.name.clone(),
        passed: failures.is_empty(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        transitions,
        final_states: runner.active_states(),
        terminal: runner.is_done(),
        failures,
        invocations: recorded,
    }
}

fn build_stubbed_callbacks(invoker: &Arc<StubInvoker>) -> HostCallbacks {
    HostCallbacks::new().with_effect_driver_arc(Arc::clone(invoker) as Arc<dyn EffectDriver>)
}

fn count_transitions(runner: &StarnessSyncRunner) -> usize {
    runner
        .trace_hub()
        .history()
        .into_iter()
        .filter(|rec| matches!(rec.event, TraceEvent::Transition { .. }))
        .count()
}

fn path_leaf(machine_id: &str, raw: &str) -> String {
    StatePath::parse(raw)
        .strip_machine_prefix(machine_id)
        .leaf()
        .map(|s| s.as_str().to_owned())
        .unwrap_or_else(|| raw.to_owned())
}

fn collect_visited_states(runner: &StarnessSyncRunner, ir: &starness_ir::MachineDef) -> Vec<String> {
    let machine_id = &ir.id;
    let mut visited = Vec::new();
    // Seed with the root initial state (sync invokes on initial state may transition before `Started` is emitted).
    visited.push(ir.initial.as_str().to_owned());

    for rec in runner.trace_hub().history() {
        match rec.event {
            TraceEvent::Started { states, .. } => {
                for s in states {
                    let leaf = path_leaf(machine_id, &s);
                    if visited.last().map(String::as_str) != Some(leaf.as_str()) {
                        visited.push(leaf);
                    }
                }
            }
            TraceEvent::Transition { to, .. } => {
                for s in to {
                    let leaf = path_leaf(machine_id, &s);
                    if visited.last().map(String::as_str) != Some(leaf.as_str()) {
                        visited.push(leaf);
                    }
                }
            }
            _ => {}
        }
    }
    visited
}

#[allow(clippy::too_many_arguments)]
fn evaluate_expectation(
    exp: &Expectation,
    runner: &StarnessSyncRunner,
    chart: &CompiledChart,
    callbacks: &[OwnedFrozenValue],
    visited: &[String],
    recorded: &[RecordedInvocation],
    invoker: &StubInvoker,
    failures: &mut Vec<String>,
) {
    match exp {
        Expectation::Terminal(state) => {
            if !runner.is_done() {
                failures.push(format!(
                    "assert_terminal(`{state}`): machine did not reach a terminal state (active: [{}])",
                    runner.active_states().join(", ")
                ));
            } else if !runner.is_in(state.as_str()) {
                failures.push(format!(
                    "assert_terminal(`{state}`): terminated in [{}], expected `{state}`",
                    runner.active_states().join(", ")
                ));
            }
        }
        Expectation::Quiescent(state) => {
            if runner.is_done() {
                failures.push(format!(
                    "assert_quiescent(`{state}`): machine reached terminal state [{}], expected quiescent `{state}`",
                    runner.active_states().join(", ")
                ));
            } else if !runner.is_in(state.as_str()) {
                failures.push(format!(
                    "assert_quiescent(`{state}`): active states are [{}], expected `{state}`",
                    runner.active_states().join(", ")
                ));
            }
        }
        Expectation::Visited { states, exact } => {
            let expected: Vec<&str> = states.iter().map(StateId::as_str).collect();
            if *exact {
                let actual: Vec<&str> = visited.iter().map(String::as_str).collect();
                if actual != expected {
                    failures.push(format!(
                        "assert_visited(exact=True): expected [{}], visited [{}]",
                        expected.join(" -> "),
                        actual.join(" -> ")
                    ));
                }
            } else {
                // Subsequence match
                let mut idx = 0usize;
                for v in visited {
                    if idx < expected.len() && v.as_str() == expected[idx] {
                        idx += 1;
                    }
                }
                if idx < expected.len() {
                    failures.push(format!(
                        "assert_visited: expected subsequence [{}] not found in visited [{}]",
                        expected.join(" -> "),
                        visited.join(" -> ")
                    ));
                }
            }
        }
        Expectation::NotVisited(states) => {
            for s in states {
                if visited.iter().any(|v| v == s.as_str()) {
                    failures.push(format!(
                        "assert_not_visited(`{s}`): state `{s}` was visited (path: [{}])",
                        visited.join(" -> ")
                    ));
                }
            }
        }
        Expectation::ContextFields(fields) => {
            let ctx = runner.context();
            for (k, expected_val) in fields {
                let actual = ctx.get(k).unwrap_or(&JsonValue::Null);
                if actual != expected_val {
                    failures.push(format!(
                        "assert_context: field `{k}` expected {expected_val}, got {actual}"
                    ));
                }
            }
        }
        Expectation::ContextPredicate {
            label,
            callback_slot,
        } => {
            let Some(cb) = callbacks.get(*callback_slot) else {
                failures.push(format!("assert_context_where: missing callback slot {callback_slot}"));
                return;
            };
            let res = with_active_type_registry(&chart.type_registry, || {
                Module::with_temp_heap(|module| {
                    let ctx_val = crate::alloc_context_on_heap(
                        &module,
                        chart.context_record_type.as_ref(),
                        Some(&chart.type_registry),
                        runner.context(),
                    )
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                    let fn_val = unsafe { cb.owned_frozen_value(module.frozen_heap()) }.to_value();
                    let mut eval = Evaluator::new(&module);
                    let out = eval
                        .eval_function(fn_val, &[ctx_val], &[])
                        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
                    Ok::<bool, anyhow::Error>(out.to_bool())
                })
            });
            match res {
                Ok(true) => {}
                Ok(false) => {
                    let desc = if label.is_empty() {
                        "predicate returned False".to_owned()
                    } else {
                        label.clone()
                    };
                    failures.push(format!("assert_context_where failed: {desc}"));
                }
                Err(e) => {
                    failures.push(format!("assert_context_where error: {e:#}"));
                }
            }
        }
        Expectation::Output(expected) => match runner.resolved_output() {
            Ok(actual) => {
                if &actual != expected {
                    failures.push(format!("assert_output: expected {expected}, got {actual}"));
                }
            }
            Err(e) => {
                failures.push(format!("assert_output evaluation error: {e:#}"));
            }
        },
        Expectation::Invoked {
            key,
            times,
            label,
            callback_slot,
        } => {
            let matching: Vec<&RecordedInvocation> = recorded
                .iter()
                .filter(|rec| recorded_matches_key(rec, key, invoker))
                .collect();

            match times {
                Some(expected_n) => {
                    if matching.len() != *expected_n {
                        failures.push(format!(
                            "assert_invoked(`{key}`): expected {expected_n} call(s), recorded {}",
                            matching.len()
                        ));
                        return;
                    }
                }
                None => {
                    if matching.is_empty() {
                        failures.push(format!(
                            "assert_invoked(`{key}`): expected at least 1 call, recorded 0"
                        ));
                        return;
                    }
                }
            }

            if let Some(slot) = callback_slot {
                let Some(cb) = callbacks.get(*slot) else {
                    failures.push(format!("assert_invoked(`{key}`): missing check callback slot {slot}"));
                    return;
                };
                for rec in matching {
                    let res = with_active_type_registry(&chart.type_registry, || {
                        Module::with_temp_heap(|module| {
                            let call_val = alloc_invocation_struct(
                                module.heap(),
                                rec.state.as_str(),
                                &rec.request,
                            );
                            let fn_val =
                                unsafe { cb.owned_frozen_value(module.frozen_heap()) }.to_value();
                            let mut eval = Evaluator::new(&module);
                            let out = eval
                                .eval_function(fn_val, &[call_val], &[])
                                .map_err(|e| anyhow::anyhow!("{e:#}"))?;
                            Ok::<bool, anyhow::Error>(out.to_bool())
                        })
                    });
                    match res {
                        Ok(true) => {}
                        Ok(false) => {
                            let desc = if label.is_empty() {
                                "check predicate returned False".to_owned()
                            } else {
                                label.clone()
                            };
                            failures.push(format!(
                                "assert_invoked(`{key}`) call #{} failed: {desc}",
                                rec.seq
                            ));
                        }
                        Err(e) => {
                            failures.push(format!(
                                "assert_invoked(`{key}`) call #{} check error: {e:#}",
                                rec.seq
                            ));
                        }
                    }
                }
            }
        }
    }
}

fn recorded_matches_key(rec: &RecordedInvocation, key: &StubKey, invoker: &StubInvoker) -> bool {
    match key {
        StubKey::State(sid) => rec.state == *sid,
        StubKey::McpTool { server, tool } => matches!(
            &rec.request,
            InvocationRequest::Mcp { server: s, tool: t, .. } if s == server && t == tool
        ),
        StubKey::TargetId(id) => {
            rec.state.as_str() == id
                || rec.branch.as_deref() == Some(id.as_str())
                || rec.invoke_id.as_deref() == Some(id.as_str())
                || matches!(&rec.request, InvocationRequest::Acp { agent_id, .. } if agent_id == id)
        }
        StubKey::Scoped { state, target_id } => {
            let ancestors = invoker.ancestors_of(rec.state.as_str());
            let under_state = rec.state == *state || ancestors.iter().any(|a| a == state.as_str());
            let matches_tid = rec.branch.as_deref() == Some(target_id.as_str())
                || rec.invoke_id.as_deref() == Some(target_id.as_str())
                || rec.state.as_str() == target_id
                || rec.state.as_str() == format!("{target_id}_run")
                || matches!(&rec.request, InvocationRequest::Acp { agent_id, .. } if agent_id == target_id);
            under_state && matches_tid
        }
    }
}

#[cfg(test)]
mod tests {
    use starness_starlark::compile_test_suite_str;

    use super::*;

    #[test]
    fn all_six_effect_domains_and_secret_redaction_and_dynamic_respond() {
        let src = r#"
load("@starness/decide", "choice", "invoke_decision", "is_yes", "jev", "noul", "selected")
load("@starness/llm", "invoke_llm", "llm_structured", "llm_text")
load("@starness/acp", "ArtifactMode", "acp_agent", "artifact_tool", "invoke_agent")
load("@starness/exec", "invoke_cmd")
load("@starness/mcp", "invoke_mcp", "mcp_stdio_server")
load("@starness/http", "HttpMethod", "http_request", "invoke_http")
load("@starness/secrets", "secret")
load(
    "@starness/test",
    "assert_context",
    "assert_invoked",
    "assert_not_visited",
    "assert_output",
    "assert_terminal",
    "assert_visited",
    "decision_answer",
    "scenario",
    "stub_agent",
    "stub_cmd",
    "stub_decision",
    "stub_http",
    "stub_llm",
    "stub_mcp",
    "stub_sequence",
    "suite",
)

Team = enum("BILLING", "TECH")
Summary = record(headline = str)
Verdict = record(ok = bool, reason = str)
Finding = record(msg = str)

Ctx = record(
    team = field(str, ""),
    headline = field(str, ""),
    pr_title = field(str, ""),
    http_status = field(int, 0),
    attempts = field(int, 0),
    findings_count = field(int, 0),
)

coder = acp_agent(id = "coder", command = "claude", args = [])
gh = mcp_stdio_server(id = "github", command = "npx", args = [])

def check_verdict(_ctx: Ctx, v: Verdict) -> str | None:
    if not v.ok and v.reason == "":
        return "rejection requires a non-empty reason"
    return None

S = state_space("triaging", "drafting", "coding", "fetching_pr", "merging", "notifying", "done", "failed")

chart = statechart(
    id = "full_pipeline",
    initial = S.triaging,
    context = Ctx(),
    states = {
        S.triaging: state(
            invoke = invoke_decision(
                provider = jev(),
                evidence = lambda ctx: {"attempts": ctx.attempts},
                questions = {
                    "proceed": noul("Proceed?", threshold = 0.8),
                    "team": choice("Team?", options = {Team.BILLING: "billing", Team.TECH: "tech"}),
                },
                on_done = [
                    outcome(
                        target = S.drafting,
                        guard = lambda _c, ev: is_yes(ev, "proceed"),
                        assign = lambda ctx, ev: update(ctx, team = selected(ev, "team") or ""),
                    ),
                    outcome(target = S.failed),
                ],
                on_error = S.failed,
            ),
        ),
        S.drafting: state(
            invoke = invoke_llm(
                model = "openai::gpt-4o-mini",
                prompt = lambda ctx: "Draft for " + ctx.team,
                schema = Summary,
                on_done = outcome(
                    target = S.coding,
                    assign = lambda ctx, ev: update(ctx, headline = llm_structured(ev, Summary).headline),
                ),
                on_error = S.failed,
            ),
        ),
        S.coding: state(
            invoke = invoke_agent(
                agent = coder,
                prompt = lambda ctx: "Implement " + ctx.headline,
                tools = [
                    artifact_tool("submit_verdict", schema = Verdict, required = True, validate = check_verdict),
                    artifact_tool("add_finding", schema = Finding, mode = ArtifactMode.append, required = False),
                ],
                on_done = outcome(
                    target = S.fetching_pr,
                    assign = lambda ctx, ev: update(
                        ctx,
                        findings_count = len(artifact_list(ev, "add_finding", Finding)),
                    ),
                ),
                on_error = S.failed,
            ),
        ),
        S.fetching_pr: state(
            invoke = invoke_mcp(
                server = gh,
                tool = "get_pr",
                arguments = lambda ctx: {"team": ctx.team},
                on_done = outcome(
                    target = S.merging,
                    assign = lambda ctx, ev: update(ctx, pr_title = str(ev["output"]["data"].get("title", ""))),
                ),
                on_error = S.failed,
            ),
        ),
        S.merging: state(
            invoke = invoke_cmd(
                cmd = ["gh", "pr", "merge", "42"],
                env = {"GH_TOKEN": secret("GH_TOKEN")},
                on_done = outcome(
                    target = S.notifying,
                    assign = lambda ctx, _ev: update(ctx, attempts = ctx.attempts + 1),
                ),
                on_error = [
                    outcome(
                        target = S.merging,
                        reenter = True,
                        guard = lambda ctx, _ev: ctx.attempts < 1,
                        assign = lambda ctx, _ev: update(ctx, attempts = ctx.attempts + 1),
                    ),
                    outcome(target = S.failed),
                ],
            ),
        ),
        S.notifying: state(
            invoke = invoke_http(
                request = lambda ctx: http_request(
                    method = HttpMethod.POST,
                    url = "https://hooks.example.com/done",
                    headers = {"Authorization": secret("HOOK_TOKEN", prefix = "Bearer ")},
                    json = {"headline": ctx.headline},
                ),
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, http_status = int(ev["output"]["status"])),
                ),
                on_error = S.failed,
            ),
        ),
        S.done: final_state(output = {"merged": True}),
        S.failed: final_state(output = {"merged": False}),
    },
)

tests = suite(
    machine = chart,
    stubs = [
        stub_decision(
            S.triaging,
            answers = {
                "proceed": decision_answer("yes", prob = 0.95),
                "team": decision_answer(Team.TECH, prob = 0.9),
            },
        ),
        stub_llm(S.drafting, output = Summary(headline = "Ship @starness/test")),
        stub_agent(
            "coder",
            text = "All good",
            artifacts = {
                "submit_verdict": Verdict(ok = True, reason = "clean"),
                "add_finding": [Finding(msg = "minor nit"), Finding(msg = "checked")],
            },
        ),
        stub_mcp(
            "github",
            tool = "get_pr",
            respond = lambda req: {"title": "PR for " + req.args["team"]},
        ),
        stub_sequence(
            S.merging,
            items = [
                stub_cmd(exit_code = 1, stderr = "transient lock"),
                stub_cmd(exit_code = 0, stdout = "merged"),
            ],
        ),
        stub_http(S.notifying, status = 201, json = {"ok": True}),
    ],
    scenarios = [
        scenario(
            name = "happy_path_with_retry_and_redaction",
            expect = [
                assert_terminal(S.done),
                assert_visited([S.triaging, S.drafting, S.coding, S.fetching_pr, S.merging, S.notifying, S.done]),
                assert_not_visited([S.failed]),
                assert_context(
                    team = "TECH",
                    headline = "Ship @starness/test",
                    pr_title = "PR for TECH",
                    http_status = 201,
                    attempts = 2,
                    findings_count = 2,
                ),
                assert_output({"merged": True}),
                assert_invoked(
                    S.merging,
                    times = 2,
                    check = lambda call: call.cmd[0] == "gh" and call.env_keys == ["GH_TOKEN"],
                    label = "exec records env_keys without secret values",
                ),
                assert_invoked(
                    S.notifying,
                    times = 1,
                    check = lambda call: call.headers["Authorization"] == "<secret:HOOK_TOKEN>",
                    label = "http redacts secret headers",
                ),
                assert_invoked(
                    "github",
                    tool = "get_pr",
                    times = 1,
                    check = lambda call: call.args["team"] == "TECH",
                ),
            ],
        ),
        scenario(
            name = "missing_required_artifact_routes_to_on_error",
            stubs = [
                stub_agent("coder", text = "forgot artifact", artifacts = {}),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.fetching_pr, S.merging]),
            ],
        ),
        scenario(
            name = "artifact_validator_failure_routes_to_on_error",
            stubs = [
                stub_agent(
                    "coder",
                    artifacts = {"submit_verdict": Verdict(ok = False, reason = "")},
                ),
            ],
            expect = [
                assert_terminal(S.failed),
            ],
        ),
        scenario(
            name = "http_transport_error_routes_to_on_error",
            stubs = [
                stub_http(S.notifying, error = "connection timed out"),
            ],
            expect = [
                assert_terminal(S.failed),
            ],
        ),
    ],
)
"#;

        let compiled = compile_test_suite_str("full_pipeline_test.star", src, None)
            .expect("test suite should statically verify and compile");
        let report = run_test_suite(&compiled, None);
        assert!(
            report.all_passed(),
            "expected all scenarios to pass, got: {report:#?}"
        );
        assert_eq!(report.passed, 4);
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn parallel_branches_virtual_clock_and_sealed_unstubbed_abort() {
        let src = r#"
load("@starness/acp", "acp_agent", "invoke_agent")
load("@starness/exec", "invoke_cmd")
load(
    "@starness/test",
    "advance_time",
    "assert_context",
    "assert_invoked",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "scenario",
    "stub_agent",
    "stub_cmd",
    "suite",
)

Ctx = record(claude_out = field(str, ""), codex_out = field(str, ""))
claude = acp_agent(id = "claude", command = "claude", args = [])
codex = acp_agent(id = "codex", command = "codex", args = [])

S = state_space("waiting", "reviewing", "done")

chart = statechart(
    id = "parallel_clock",
    initial = S.waiting,
    context = Ctx(),
    states = {
        S.waiting: state(
            after = after(delay = 30000, target = S.reviewing),
        ),
        S.reviewing: parallel_state(
            branches = {
                "claude": invoke_agent(
                    agent = claude,
                    prompt = "Review A",
                    on_done = outcome(
                        assign = lambda ctx, ev: update(ctx, claude_out = str(ev["output"]["text"])),
                    ),
                ),
                "codex": invoke_agent(
                    agent = codex,
                    prompt = "Review B",
                    on_done = outcome(
                        assign = lambda ctx, ev: update(ctx, codex_out = str(ev["output"]["text"])),
                    ),
                ),
            },
            on_done = S.done,
        ),
        S.done: final_state(),
    },
)

tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "advance_time_triggers_parallel_branches",
            stubs = [
                stub_agent("S.reviewing.claude", text = "LGTM from claude"),
                stub_agent("codex", text = "LGTM from codex"),
            ],
            steps = [
                assert_state(S.waiting),
                advance_time("10s"),
                assert_state(S.waiting),
                advance_time("20s"),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context(claude_out = "LGTM from claude", codex_out = "LGTM from codex"),
                assert_invoked("S.reviewing.claude", times = 1),
                assert_invoked("codex", times = 1),
            ],
        ),
        scenario(
            name = "unstubbed_branch_aborts_sealed_scenario",
            stubs = [
                stub_agent("claude", text = "only claude stubbed"),
            ],
            steps = [
                advance_time("30s"),
            ],
            expect = [
                assert_terminal(S.done),
            ],
        ),
    ],
)
"#;

        let compiled = compile_test_suite_str("parallel_clock_test.star", src, None)
            .expect("parallel_clock_test should compile");
        let report = run_test_suite(&compiled, None);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        let failed_sc = &report.scenarios[1];
        assert!(!failed_sc.passed);
        assert!(
            failed_sc
                .failures
                .iter()
                .any(|f| f.contains("unstubbed `acp` invoke")),
            "expected UnstubbedInvoke failure, got: {:?}",
            failed_sc.failures
        );
    }

    #[test]
    fn static_verification_rejects_mismatched_kind_bad_schema_and_unknown_context_field() {
        let bad_kind = r#"
load("@starness/exec", "invoke_cmd")
load("@starness/test", "scenario", "stub_llm", "suite")
S = state_space("merging", "done")
chart = statechart(
    id = "m",
    initial = S.merging,
    states = {
        S.merging: state(invoke = invoke_cmd(cmd = ["echo", "hi"], on_done = S.done)),
        S.done: final_state(),
    },
)
tests = suite(machine = chart, stubs = [stub_llm(S.merging, text = "wrong")], scenarios = [])
"#;
        let err = compile_test_suite_str("bad_kind.star", bad_kind, None)
            .expect_err("stub_llm on exec state must fail static check");
        assert!(
            err.to_string().contains("incompatible with state `merging` which invokes `exec`"),
            "unexpected error: {err}"
        );

        let bad_ctx = r#"
load("@starness/test", "assert_context", "scenario", "suite")
Ctx = record(approvals = field(int, 0))
S = state_space("done")
chart = statechart(id = "m", initial = S.done, context = Ctx(), states = {S.done: final_state()})
tests = suite(
    machine = chart,
    scenarios = [
        scenario(name = "s", expect = [assert_context(approvals = "two")]),
    ],
)
"#;
        let err = compile_test_suite_str("bad_ctx.star", bad_ctx, None)
            .expect_err("wrong context field type must fail static check");
        assert!(
            err.to_string().contains("context field `approvals`"),
            "unexpected error: {err}"
        );

        let bad_question = r#"
load("@starness/decide", "invoke_decision", "jev", "noul")
load("@starness/test", "stub_decision", "suite")
S = state_space("t", "done")
chart = statechart(
    id = "m",
    initial = S.t,
    states = {
        S.t: state(invoke = invoke_decision(provider = jev(), evidence = {}, questions = {"refund": noul("Refund?")}, on_done = S.done)),
        S.done: final_state(),
    },
)
tests = suite(machine = chart, stubs = [stub_decision(S.t, answers = {"typo": True})])
"#;
        let err = compile_test_suite_str("bad_q.star", bad_question, None)
            .expect_err("undeclared decision question key must fail static check");
        assert!(
            err.to_string().contains("answer key `typo` is not declared"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn dynamic_agent_spec_and_decision_model_resolve_from_context() {
        let src = r#"
load("@starness/acp", "agent_spec", "invoke_agent")
load("@starness/decide", "invoke_decision", "is_yes", "noul")
load(
    "@starness/test",
    "assert_invoked",
    "assert_terminal",
    "decision_answer",
    "scenario",
    "stub_agent",
    "stub_decision",
    "suite",
)

Ctx = record(
    agent = field(str, "claude"),
    decision_model = field(str, "gpt-6-luna"),
    cwd = field(str, ""),
)
S = state_space("review", "gate", "done", "failed")

chart = statechart(
    id = "dynamic_cfg",
    initial = S.review,
    context = Ctx(),
    states = {
        S.review: state(
            invoke = invoke_agent(
                agent = lambda ctx: agent_spec(ctx.agent, read_only = True, cwd = ctx.cwd or None),
                prompt = "Inspect",
                on_done = S.gate,
                on_error = S.failed,
            ),
        ),
        S.gate: state(
            invoke = invoke_decision(
                provider = lambda ctx: ctx.decision_model,
                evidence = {"ok": True},
                questions = {"ship": noul("Ship it?")},
                on_done = [
                    outcome(target = S.done, guard = lambda _c, ev: is_yes(ev, "ship")),
                    outcome(target = S.failed),
                ],
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)

tests = suite(
    machine = chart,
    stubs = [
        stub_agent(S.review, text = "looks good"),
        stub_decision(S.gate, answers = {"ship": decision_answer("yes", prob = 0.95)}),
    ],
    scenarios = [
        scenario(
            name = "override_codex_and_gemini_at_start_time",
            context = {"agent": "codex", "decision_model": "gemini-2.5-flash", "cwd": "/tmp/repo"},
            expect = [
                assert_terminal(S.done),
                assert_invoked(
                    S.review,
                    times = 1,
                    check = lambda call: call.harness == "codex"
                        and call.protocol == "CODEX_CLI"
                        and call.config["sandbox"] == "read-only",
                ),
                assert_invoked(
                    S.gate,
                    times = 1,
                    check = lambda call: call.provider == "gemini",
                ),
            ],
        ),
        scenario(
            name = "override_agy_and_openrouter_at_start_time",
            context = {"agent": "agy", "decision_model": "openai/gpt-6-luna"},
            expect = [
                assert_terminal(S.done),
                assert_invoked(
                    S.review,
                    times = 1,
                    check = lambda call: call.harness == "agy"
                        and call.protocol == "AGY_CLI"
                        and call.config["sandbox"] == "read-only",
                ),
                assert_invoked(
                    S.gate,
                    times = 1,
                    check = lambda call: call.provider == "openrouter",
                ),
            ],
        ),
    ],
)
"#;
        let compiled = compile_test_suite_str("dynamic_cfg_test.star", src, None)
            .expect("dynamic_cfg_test should compile");
        let report = run_test_suite(&compiled, None);
        assert_eq!(report.passed, 2, "report={report:#?}");
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn deploy_run_state_not_rewritten_and_explicit_branch_name_matches() {
        let deploy_src = r#"
load("@starness/exec", "invoke_cmd")
S = state_space("deploy_run", "done", "failed")
chart = statechart(
    id = "legit_deploy_run",
    initial = S.deploy_run,
    states = {
        S.deploy_run: state(
            invoke = invoke_cmd(
                cmd = ["echo", "deploying"],
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let deploy_chart = starness_starlark::compile_starlark_str("deploy.star", deploy_src, None)
            .expect("deploy chart compiles");
        let deploy_node = deploy_chart
            .ir
            .states
            .get(&StateId::from("deploy_run"))
            .expect("deploy_run node");
        assert!(deploy_node.invoke()[0].branch_name.is_none());

        let mut wrong_stub = BTreeMap::new();
        wrong_stub.insert(
            StubKey::TargetId("deploy".to_owned()),
            StubSpec {
                key: StubKey::TargetId("deploy".to_owned()),
                kind: InvokeKind::Exec,
                plan: StubPlan::Static(StubResult::Ok(StubPayload::Exec(
                    starness_starlark::ExecStubOutput {
                        stdout: "wrong".to_owned(),
                        stderr: String::new(),
                        exit_code: 0,
                    },
                ))),
            },
        );
        let invoker = Arc::new(StubInvoker::new(
            deploy_chart.clone(),
            wrong_stub,
            Vec::new(),
        ));
        let runner = StarnessSyncRunner::start(&deploy_chart, build_stubbed_callbacks(&invoker))
            .expect("sync runner starts and records abort on unstubbed invoke");
        assert!(
            matches!(
                invoker.take_abort(),
                Some(ScenarioAbort::UnstubbedInvoke { ref state, .. }) if state == "deploy_run"
            ),
            "stub keyed by `deploy` must NOT match a state legitimately named `deploy_run` (got state {:?})",
            runner.active_states()
        );
        assert!(invoker.recorded().is_empty());

        let parallel_src = r#"
load("@starness/exec", "invoke_cmd")
S = state_space("checks", "done", "failed")
chart = statechart(
    id = "parallel_branch_test",
    initial = S.checks,
    states = {
        S.checks: parallel_state(
            branches = {
                "lint": invoke_cmd(cmd = ["echo", "lint"]),
            },
            on_done = S.done,
            on_error = S.failed,
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let parallel_chart =
            starness_starlark::compile_starlark_str("parallel.star", parallel_src, None)
                .expect("parallel chart compiles");
        let mut branch_stubs = BTreeMap::new();
        branch_stubs.insert(
            StubKey::TargetId("lint".to_owned()),
            StubSpec {
                key: StubKey::TargetId("lint".to_owned()),
                kind: InvokeKind::Exec,
                plan: StubPlan::Static(StubResult::Ok(StubPayload::Exec(
                    starness_starlark::ExecStubOutput {
                        stdout: "lint-ok".to_owned(),
                        stderr: String::new(),
                        exit_code: 0,
                    },
                ))),
            },
        );
        let p_invoker = Arc::new(StubInvoker::new(
            parallel_chart.clone(),
            branch_stubs,
            Vec::new(),
        ));
        let runner =
            StarnessSyncRunner::start(&parallel_chart, build_stubbed_callbacks(&p_invoker))
                .expect("explicit branch_name stub should match");
        assert!(runner.is_in("done"));
        let log = p_invoker.recorded();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].branch.as_deref(), Some("lint"));
    }

    #[test]
    fn sync_test_runner_supports_typed_launch_input_and_on_final() {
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
    id = "typed_child_sync",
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
S = state_space("run_child", "ok", "nope", "failed")
chart = statechart(
    id = "typed_parent_sync",
    initial = S.run_child,
    context = ParentCtx(),
    states = {
        S.run_child: state(
            invoke = invoke_statechart(
                id = "check_child",
                chart = child_chart,
                input = lambda ctx: ChildInput(item = "widget", approve = ctx.approve),
                on_final = {
                    ChildS.approved: outcome(
                        target = S.ok,
                        assign = lambda ctx, ev: update(
                            ctx,
                            branch = "approved",
                            summary = statechart_output(ev, ChildOut).summary,
                        ),
                    ),
                    ChildS.rejected: outcome(
                        target = S.nope,
                        assign = lambda ctx, ev: update(
                            ctx,
                            branch = "rejected",
                            summary = statechart_output(ev, ChildOut).summary,
                        ),
                    ),
                },
                on_error = S.failed,
            ),
        ),
        S.ok: final_state(),
        S.nope: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let test_src = r#"
load("parent.star", "chart", "S")
load(
    "@starness/test",
    "assert_context",
    "assert_terminal",
    "scenario",
    "stub_statechart",
    "suite",
)

tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "child_approved_routes_to_ok",
            context = {"approve": True},
            stubs = [
                stub_statechart(S.run_child, real_statechart = True, stubs = []),
            ],
            expect = [
                assert_terminal(S.ok),
                assert_context(branch = "approved", summary = "ok:item:widget"),
            ],
        ),
        scenario(
            name = "child_rejected_routes_to_nope",
            context = {"approve": False},
            stubs = [
                stub_statechart(S.run_child, real_statechart = True, stubs = []),
            ],
            expect = [
                assert_terminal(S.nope),
                assert_context(branch = "rejected", summary = "no:item:widget"),
            ],
        ),
    ],
)
"#;
        let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([
            ("child.star".to_owned(), child_src.to_owned()),
            ("parent.star".to_owned(), parent_src.to_owned()),
        ]));
        let compiled = starness_starlark::compile_test_suite_with_resolver(
            "typed_child_test.star",
            test_src,
            None,
            &resolver,
        )
        .expect("typed parent/child test suite compiles");
        let report = run_test_suite(&compiled, None);
        assert!(
            report.all_passed(),
            "expected both on_final scenarios to pass, got: {report:#?}"
        );
        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn run_test_suite_supports_typed_input_scenarios_and_reports_invalid_input() {
        let machine_src = r#"
In = record(
    item = str,
    urgent = field(bool, False),
)
Ctx = record(
    label = str,
    urgent = bool,
)
S = state_space("route", "fast", "normal")
chart = statechart(
    id = "typed_top",
    input = In,
    context = lambda inp: Ctx(label = "job:" + inp.item, urgent = inp.urgent),
    initial = S.route,
    states = {
        S.route: state(
            always = [
                outcome(target = S.fast, guard = lambda ctx, _ev: ctx.urgent),
                outcome(target = S.normal),
            ],
        ),
        S.fast: final_state(output = lambda ctx: {"label": ctx.label}),
        S.normal: final_state(output = lambda ctx: {"label": ctx.label}),
    },
)
"#;
        let test_src = r#"
load("machine.star", "chart", "S")
load(
    "@starness/test",
    "assert_context",
    "assert_terminal",
    "scenario",
    "suite",
)

tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "urgent_routes_fast",
            context = {"item": "deploy", "urgent": True},
            expect = [
                assert_terminal(S.fast),
                assert_context(label = "job:deploy", urgent = True),
            ],
        ),
        scenario(
            name = "default_urgent_routes_normal",
            context = {"item": "report"},
            expect = [
                assert_terminal(S.normal),
                assert_context(label = "job:report", urgent = False),
            ],
        ),
        scenario(
            name = "invalid_input_fails_cleanly",
            context = {"item": 123},
            expect = [assert_terminal(S.normal)],
        ),
    ],
)
"#;
        let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([(
            "machine.star".to_owned(),
            machine_src.to_owned(),
        )]));
        let compiled = starness_starlark::compile_test_suite_with_resolver(
            "typed_top_test.star",
            test_src,
            None,
            &resolver,
        )
        .expect("typed top-level suite compiles");
        let report = run_test_suite(&compiled, None);
        assert_eq!(report.passed, 2, "report: {report:#?}");
        assert_eq!(report.failed, 1, "report: {report:#?}");
        let bad = report
            .scenarios
            .iter()
            .find(|s| s.name == "invalid_input_fails_cleanly")
            .expect("invalid scenario present");
        assert!(!bad.passed);
        assert!(
            bad.failures
                .iter()
                .any(|f| f.contains("failed to initialize statechart context")),
            "expected context init failure, got {:?}",
            bad.failures
        );
    }

    #[test]
    fn stub_llm_emits_canonical_message_parts_without_legacy_envelope() {
        let machine_src = r#"
load("@starness/llm", "LlmMessage", "assistant_msg", "has_tool_calls", "invoke_llm", "llm_model", "llm_tool_call", "tool_def", "tool_result")
BashArgs = record(cmd = str)
Ctx = record(messages = field(list[LlmMessage], []))
S = state_space("ask", "done")
chart = statechart(
    id = "stub_llm_canon",
    initial = S.ask,
    context = Ctx(),
    states = {
        S.ask: state(
            invoke = invoke_llm(
                model = llm_model("gpt-6-luna"),
                messages = lambda ctx: ctx.messages if len(ctx.messages) > 0 else [{"role": "user", "text": "go"}],
                tools = [tool_def("bash", schema = BashArgs)],
                on_done = [
                    outcome(
                        guard = lambda _ctx, ev: has_tool_calls(ev),
                        target = S.done,
                        assign = lambda ctx, ev: update(
                            ctx,
                            messages = ctx.messages + [
                                assistant_msg(ev),
                                tool_result(llm_tool_call(ev), {"stderr": "boom"}, is_error = True),
                            ],
                        ),
                    ),
                    outcome(target = S.done),
                ],
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let test_src = r#"
load("@starness/test", "assert_context_where", "assert_terminal", "scenario", "stub_llm", "suite")
load("machine.star", "S", "chart")
tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "canonical_parts",
            stubs = [
                stub_llm(
                    S.ask,
                    text = "Running bash",
                    tool_calls = [{"id": "c1", "name": "bash", "args": {"cmd": "false"}}],
                ),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context_where(
                    lambda ctx: (
                        len(ctx.messages) == 2
                        and ctx.messages[0].raw != None
                        and "parts" in ctx.messages[0].raw
                        and "$starness_llm_msg" not in ctx.messages[0].raw
                        and ctx.messages[0].raw["parts"][1]["tool_call"]["call_id"] == "c1"
                        and ctx.messages[1].is_error == True
                    ),
                    label = "stub_llm emits canonical parts without $starness_llm_msg",
                ),
            ],
        ),
    ],
)
"#;
        let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([(
            "machine.star".to_owned(),
            machine_src.to_owned(),
        )]));
        let compiled = starness_starlark::compile_test_suite_with_resolver(
            "stub_llm_canon_test.star",
            test_src,
            None,
            &resolver,
        )
        .expect("stub_llm_canon_test compiles");
        let report = run_test_suite(&compiled, None);
        assert_eq!(report.passed, 1, "report: {report:#?}");
        assert_eq!(report.failed, 0, "report: {report:#?}");
    }

    #[test]
    fn starness_test_runs_invoke_clock_in_process_and_advances_with_virtual_time() {
        let machine_src = r#"
load("@starness/clock", "invoke_clock", "clock_result")

S = state_space("t1", "wait", "t2", "done")
chart = statechart(
    id = "clock_test_m",
    initial = S.t1,
    context = {"first": 0, "second": 0, "second_rfc": ""},
    states = {
        S.t1: state(
            invoke = invoke_clock(
                tz = "UTC",
                on_done = outcome(
                    target = S.wait,
                    assign = lambda ctx, ev: update(ctx, first = clock_result(ev).epoch_ms),
                ),
            ),
        ),
        S.wait: state(on = [transition(event = "NEXT", target = S.t2)]),
        S.t2: state(
            invoke = invoke_clock(
                tz = "UTC",
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(
                        ctx,
                        second = clock_result(ev).epoch_ms,
                        second_rfc = clock_result(ev).rfc3339,
                    ),
                ),
            ),
        ),
        S.done: final_state(output = lambda ctx: ctx),
    },
)
"#;
        let test_src = r#"
load("@starness/test", "suite", "scenario", "send_event", "advance_time", "assert_terminal", "assert_context")
load("machine.star", "S", machine = "chart")

test_suite = suite(
    machine = machine,
    scenarios = [
        scenario(
            name = "clock_advances_without_mocks",
            steps = [
                advance_time("1h"),
                send_event("NEXT"),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context(
                    first = 0,
                    second = 3600000,
                    second_rfc = "1970-01-01T01:00:00.000Z",
                ),
            ],
        ),
    ],
)
"#;
        let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([(
            "machine.star".to_owned(),
            machine_src.to_owned(),
        )]));
        let compiled = starness_starlark::compile_test_suite_with_resolver(
            "clock_test.star",
            test_src,
            None,
            &resolver,
        )
        .expect("clock_test compiles");
        let report = run_test_suite(&compiled, None);
        assert_eq!(report.passed, 1, "report: {report:#?}");
        assert_eq!(report.failed, 0, "report: {report:#?}");
    }

    #[test]
    fn starness_test_real_statechart_child_shares_parent_virtual_clock() {
        let child_src = r#"
load("@starness/clock", "invoke_clock", "clock_result")

ChildCtx = record(ts = field(int, 0))
S = state_space("read", "done")
chart = statechart(
    id = "child_clk",
    initial = S.read,
    context = ChildCtx(),
    states = {
        S.read: state(
            invoke = invoke_clock(
                tz = "UTC",
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, ts = clock_result(ev).epoch_ms),
                ),
            ),
        ),
        S.done: final_state(output = lambda ctx: {"ts": ctx.ts}),
    },
)
"#;
        let parent_src = r#"
load("@starness/statechart", "invoke_statechart", "statechart_output")
load("child.star", child_chart = "chart")

ParentCtx = record(child_ts = field(int, -1))
S = state_space("wait", "call", "done")
chart = statechart(
    id = "parent_clk",
    initial = S.wait,
    context = ParentCtx(),
    states = {
        S.wait: state(on = [transition(event = "GO", target = S.call)]),
        S.call: state(
            invoke = invoke_statechart(
                chart = child_chart,
                on_done = outcome(
                    target = S.done,
                    assign = lambda ctx, ev: update(ctx, child_ts = statechart_output(ev)["ts"]),
                ),
            ),
        ),
        S.done: final_state(output = lambda ctx: {"child_ts": ctx.child_ts}),
    },
)
"#;
        let test_src = r#"
load("@starness/test", "suite", "scenario", "advance_time", "send_event", "stub_statechart", "assert_terminal", "assert_context")
load("parent.star", "S", machine = "chart")

test_suite = suite(
    machine = machine,
    scenarios = [
        scenario(
            name = "child_reads_advanced_parent_clock",
            stubs = [stub_statechart(S.call, real_statechart = True)],
            steps = [advance_time("10m"), send_event("GO")],
            expect = [
                assert_terminal(S.done),
                assert_context(child_ts = 600000),
            ],
        ),
    ],
)
"#;
        let resolver = starness_starlark::InMemoryResolver::new(HashMap::from([
            ("child.star".to_owned(), child_src.to_owned()),
            ("parent.star".to_owned(), parent_src.to_owned()),
        ]));
        let compiled = starness_starlark::compile_test_suite_with_resolver(
            "child_clock_test.star",
            test_src,
            None,
            &resolver,
        )
        .expect("child_clock_test compiles");
        let report = run_test_suite(&compiled, None);
        assert_eq!(report.passed, 1, "report: {report:#?}");
        assert_eq!(report.failed, 0, "report: {report:#?}");
    }
}
