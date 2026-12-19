//! `@starness/test` — Pure-data test suite IR, Starlark `TestSuite` value, and ahead-of-time
//! static validator for `starness check` and `starness test`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use allocative::Allocative;
use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use starlark::any::ProvidesStaticType;
use starlark::coerce::Coerce;
use starlark::starlark_complex_value;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::record::Record;
use starlark::values::{
    Freeze, FreezeResult, Freezer, Heap, NoSerialize, OwnedFrozenValue, StarlarkValue, Trace,
    Value, ValueLike, starlark_value,
};
use starness_ir::{
    BuiltinService, InvokeDef, MachineDef, RecordFieldShape, ServiceRef, StateId, StateKind,
    StateNodeDef, TypeShape,
};

use crate::loader::CompiledChart;
use crate::types::{
    AgentToolDataGen, ArtifactMode, FrozenStarlarkMachine, INVOKE_STATECHART_REF_KEY,
    INVOKE_STATECHART_SLOT_KEY, INVOKE_TOOL_SLOT_KEY, StarlarkMachine, StarlarkStateId,
};

/// Unique structural key for binding a stub without input matchers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum StubKey {
    /// Atomic state invoke: `stub_llm(S.auto_replying, ...)`
    State(StateId),
    /// Named parallel branch, batch item ID, or ACP agent ID: `stub_agent("claude", ...)`
    TargetId(String),
    /// Scoped parallel branch or invoke ID under a specific state: `"S.reviewing.claude"` or `"reviewing.claude"`
    Scoped { state: StateId, target_id: String },
    /// MCP server + tool pair: `stub_mcp("github", tool = "get_pr", ...)`
    McpTool { server: String, tool: String },
}

impl fmt::Display for StubKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(s) => write!(f, "state:{s}"),
            Self::TargetId(id) => write!(f, "target:{id}"),
            Self::Scoped { state, target_id } => write!(f, "{state}.{target_id}"),
            Self::McpTool { server, tool } => write!(f, "mcp:{server}.{tool}"),
        }
    }
}

/// Built-in effect domain targeted by a stub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InvokeKind {
    Decide,
    Llm,
    Acp,
    Exec,
    Mcp,
    Http,
    StateChart,
}

impl InvokeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decide => "decide",
            Self::Llm => "llm",
            Self::Acp => "acp",
            Self::Exec => "exec",
            Self::Mcp => "mcp",
            Self::Http => "http",
            Self::StateChart => "statechart",
        }
    }

    pub fn from_service_ref(src: &ServiceRef) -> Option<Self> {
        match src {
            ServiceRef::Builtin(builtin) => match builtin {
                BuiltinService::Decide => Some(Self::Decide),
                BuiltinService::Llm => Some(Self::Llm),
                BuiltinService::Acp => Some(Self::Acp),
                BuiltinService::Exec => Some(Self::Exec),
                BuiltinService::Mcp => Some(Self::Mcp),
                BuiltinService::Http => Some(Self::Http),
                BuiltinService::Statechart => Some(Self::StateChart),
                BuiltinService::Batch => None,
            },
            ServiceRef::Custom(_) => None,
        }
    }
}

impl fmt::Display for InvokeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Forced error outcome that routes an invoke directly to `on_error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StubError {
    pub code: String,
    pub message: String,
    pub details: Option<JsonValue>,
}

/// Either a domain-typed canned success payload or a forced `on_error` trigger.
pub type StubResult = Result<StubPayload, StubError>;

/// Domain-typed canned output returned by a stub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StubPayload {
    Decide(DecideStubOutput),
    Llm(LlmStubOutput),
    Acp(AcpStubOutput),
    Exec(ExecStubOutput),
    Mcp(McpStubOutput),
    Http(HttpStubOutput),
    StateChart(StateChartStubOutput),
}

impl StubPayload {
    pub fn kind(&self) -> InvokeKind {
        match self {
            Self::Decide(_) => InvokeKind::Decide,
            Self::Llm(_) => InvokeKind::Llm,
            Self::Acp(_) => InvokeKind::Acp,
            Self::Exec(_) => InvokeKind::Exec,
            Self::Mcp(_) => InvokeKind::Mcp,
            Self::Http(_) => InvokeKind::Http,
            Self::StateChart(_) => InvokeKind::StateChart,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateChartStubOutput {
    pub final_state: String,
    #[serde(default)]
    pub output: JsonValue,
    #[serde(default)]
    pub context: Option<JsonValue>,
    #[serde(default)]
    pub usage: Option<StubUsage>,
    #[serde(default)]
    pub real_statechart: bool,
    #[serde(default)]
    pub child_stubs: Vec<StubSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecideStubOutput {
    pub answers: BTreeMap<String, DecisionAnswerVal>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionAnswerVal {
    pub answer: JsonValue,
    pub prob: f64,
    pub rationale: String,
    #[serde(default)]
    pub refused: bool,
    #[serde(default)]
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallVal {
    pub id: String,
    pub name: String,
    pub args: JsonValue,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StubUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmStubOutput {
    pub text: String,
    pub structured: Option<JsonValue>,
    pub tool_calls: Vec<ToolCallVal>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcpStubOutput {
    pub text: String,
    /// Keyed by `artifact_tool` name; validated through production schema & `required` gate.
    pub artifacts: BTreeMap<String, JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<StubUsage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecStubOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpStubOutput {
    pub result: JsonValue,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpStubOutput {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    pub json: Option<JsonValue>,
}

/// Execution plan attached to a single `StubKey`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StubPlan {
    Static(StubResult),
    Sequence {
        items: Vec<StubResult>,
        repeat_last: bool,
    },
    /// Index into `CompiledTestSuite::callbacks` holding the frozen Starlark `respond` callable.
    Dynamic { callback_slot: usize },
}

/// Single compiled stub specification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StubSpec {
    pub key: StubKey,
    pub kind: InvokeKind,
    pub plan: StubPlan,
}

/// Interactive step executed once the machine reaches quiescence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ScenarioStep {
    SendEvent {
        event: String,
        payload: JsonValue,
    },
    AdvanceTimeMs(u64),
    AssertActiveStates(Vec<StateId>),
}

/// Post-run assertion evaluated against final state, context, output, and recorded invocations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expectation {
    Terminal(StateId),
    Quiescent(StateId),
    Visited {
        states: Vec<StateId>,
        exact: bool,
    },
    NotVisited(Vec<StateId>),
    ContextFields(BTreeMap<String, JsonValue>),
    ContextPredicate {
        label: String,
        callback_slot: usize,
    },
    Output(JsonValue),
    Invoked {
        key: StubKey,
        times: Option<usize>,
        label: String,
        callback_slot: Option<usize>,
    },
}

/// Single compiled test scenario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioSpec {
    pub name: String,
    pub context_overrides: BTreeMap<String, JsonValue>,
    pub stubs: BTreeMap<StubKey, StubSpec>,
    pub steps: Vec<ScenarioStep>,
    pub expectations: Vec<Expectation>,
    pub max_transitions: usize,
}

/// Pure-Rust test suite specification (paired with `CompiledChart` + frozen callbacks).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestSuiteSpecData {
    pub base_stubs: BTreeMap<StubKey, StubSpec>,
    pub scenarios: Vec<ScenarioSpec>,
}

/// Compiled, statically verified test suite ready for `starness-runtime` execution.
#[derive(Debug, Clone)]
pub struct CompiledTestSuite {
    pub chart: CompiledChart,
    pub base_stubs: BTreeMap<StubKey, StubSpec>,
    pub scenarios: Vec<ScenarioSpec>,
    pub callbacks: Vec<OwnedFrozenValue>,
}

/// Wrapper implementing `Trace` / `Freeze` / `Allocative` for `TestSuiteSpecData`.
#[derive(Debug, Clone, PartialEq, Allocative)]
pub struct TestSuiteDataHolder(#[allocative(skip)] pub TestSuiteSpecData);

unsafe impl<'v> Trace<'v> for TestSuiteDataHolder {
    fn trace(&mut self, _tracer: &starlark::values::Tracer<'v>) {}
}

impl Freeze for TestSuiteDataHolder {
    type Frozen = Self;
    fn freeze(self, _freezer: &Freezer) -> FreezeResult<Self::Frozen> {
        Ok(self)
    }
}

/// Typed Starlark `TestSuite` value returned by `@starness/test`'s `suite(...)`.
#[derive(Debug, Clone, Coerce, Trace, Freeze, ProvidesStaticType, NoSerialize, Allocative)]
#[repr(C)]
pub struct StarlarkTestSuiteGen<V> {
    pub machine: V,
    pub spec: TestSuiteDataHolder,
    pub callbacks: Vec<V>,
}

impl<V> fmt::Display for StarlarkTestSuiteGen<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "test_suite(scenarios={})",
            self.spec.0.scenarios.len()
        )
    }
}

#[starlark_value(type = "TestSuite")]
impl<'v, V: ValueLike<'v>> StarlarkValue<'v> for StarlarkTestSuiteGen<V>
where
    Self: ProvidesStaticType<'v>,
{
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "scenario_count" => Some(heap.alloc(self.spec.0.scenarios.len() as i32)),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["scenario_count".to_owned()]
    }
}

starlark_complex_value!(pub StarlarkTestSuite);

// ---------------------------------------------------------------------------
// Duration Parsing
// ---------------------------------------------------------------------------

/// Parses a human duration string (`"500ms"`, `"30s"`, `"5m"`, `"24h"`) or integer ms.
pub fn parse_duration_ms(val: Value<'_>) -> anyhow::Result<u64> {
    if let Some(i) = val.unpack_i32() {
        if i < 0 {
            bail!("duration must be non-negative, got {i}");
        }
        return Ok(i as u64);
    }
    if let Some(s) = val.unpack_str() {
        return parse_duration_str_ms(s);
    }
    bail!(
        "advance_time `duration` must be a duration string (e.g. \"30s\", \"24h\") or non-negative int ms, got `{}`",
        val.get_type()
    )
}

pub fn parse_duration_str_ms(raw: &str) -> anyhow::Result<u64> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("duration string must not be empty");
    }
    let (num_str, mult): (&str, u64) = if let Some(n) = s.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1_000)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3_600_000)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86_400_000)
    } else {
        bail!("invalid duration `{s}` (expected suffix `ms`, `s`, `m`, `h`, or `d`)");
    };
    let num: f64 = num_str
        .trim()
        .parse()
        .with_context(|| format!("invalid numeric duration `{s}`"))?;
    if !num.is_finite() || num < 0.0 {
        bail!("duration must be a non-negative finite number, got `{s}`");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok((num * mult as f64).round() as u64)
}

// ---------------------------------------------------------------------------
// Parsing Starlark values into TestSuiteSpecData + Static Verification
// ---------------------------------------------------------------------------

struct ChildChartMeta {
    id: String,
    final_states: Vec<String>,
    context_fields: Option<HashMap<String, TypeShape>>,
    final_output_shapes: HashMap<String, TypeShape>,
}

struct MachineIndex<'a, 'v> {
    ir: &'a MachineDef,
    states: HashMap<String, &'a StateNodeDef>,
    parent_of: HashMap<String, String>,
    invokes: Vec<IndexedInvoke<'a>>,
    handled_events: HashSet<String>,
    tool_shapes: HashMap<String, ToolMeta>,
    context_fields: Option<HashMap<String, TypeShape>>,
    child_charts: HashMap<String, ChildChartMeta>,
    child_values: HashMap<String, Value<'v>>,
}

struct ToolMeta {
    name: String,
    mode: ArtifactMode,
    shape: TypeShape,
}

struct IndexedInvoke<'a> {
    state_id: String,
    parent_state: Option<String>,
    grandparent_state: Option<String>,
    kind: Option<InvokeKind>,
    is_batch: bool,
    invoke_id: Option<String>,
    agent_id: Option<String>,
    mcp_server_id: Option<String>,
    mcp_tool: Option<String>,
    invoke_def: &'a InvokeDef,
}

impl<'a, 'v> MachineIndex<'a, 'v> {
    fn build(machine_val: Value<'v>, ir: &'a MachineDef) -> Self {
        let mut states = HashMap::new();
        let mut parent_of = HashMap::new();
        let mut invokes = Vec::new();
        let mut handled_events = HashSet::new();

        collect_machine_index(
            None,
            &ir.states,
            &mut states,
            &mut parent_of,
            &mut invokes,
            &mut handled_events,
        );

        let mut tool_shapes = HashMap::new();
        let mut context_fields = None;
        let mut child_charts = HashMap::new();
        let mut child_values = HashMap::new();

        fn extract_child_meta<'v>(val: Value<'v>) -> Option<ChildChartMeta> {
            let (ir, initial_rec, final_meta) = if let Some(m) = val.downcast_ref::<StarlarkMachine<'v>>() {
                (
                    &m.ir.0,
                    m.initial_record_context,
                    m.final_output_meta
                        .iter()
                        .map(|fm| (fm.state_id.clone(), fm.explicit_type, fm.static_record))
                        .collect::<Vec<_>>(),
                )
            } else {
                let m = val.downcast_ref::<FrozenStarlarkMachine>()?;
                (
                    &m.ir.0,
                    m.initial_record_context.map(|v| v.to_value()),
                    m.final_output_meta
                        .iter()
                        .map(|fm| {
                            (
                                fm.state_id.clone(),
                                fm.explicit_type.map(|v| v.to_value()),
                                fm.static_record.map(|v| v.to_value()),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            };
            let final_states: Vec<String> = ir
                .final_state_ids()
                .into_iter()
                .map(|s| s.as_str().to_owned())
                .collect();
            let ctx_fields = ir
                .schema
                .context
                .as_ref()
                .and_then(|ctx| record_fields_from_shape(&ctx.shape))
                .or_else(|| initial_rec.and_then(extract_record_fields_from_value));
            let mut final_output_shapes = HashMap::new();
            for (state_id, named) in &ir.schema.final_outputs {
                final_output_shapes.insert(state_id.as_str().to_owned(), named.shape.clone());
            }
            for (state_id, explicit_ty, static_rec) in final_meta {
                if final_output_shapes.contains_key(&state_id) {
                    continue;
                }
                if let Some(ty_val) = explicit_ty
                    && let Ok(shape) = crate::schema::parse_type_expr(&ty_val.to_string())
                {
                    final_output_shapes.insert(state_id, shape);
                    continue;
                }
                if let Some(rec_val) = static_rec
                    && let Some(fields_map) = extract_record_fields_from_value(rec_val)
                {
                    let fields_vec = fields_map
                        .into_iter()
                        .map(|(name, shape)| starness_ir::RecordFieldShape {
                            name,
                            shape,
                            has_default: false,
                        })
                        .collect();
                    final_output_shapes.insert(state_id, TypeShape::Record(fields_vec));
                }
            }
            Some(ChildChartMeta {
                id: ir.id.clone(),
                final_states,
                context_fields: ctx_fields,
                final_output_shapes,
            })
        }

        if let Some(m) = machine_val.downcast_ref::<StarlarkMachine<'v>>() {
            for (idx, tool) in m.tool_slots.iter().enumerate() {
                if let AgentToolDataGen::Artifact {
                    name, mode, shape, ..
                } = tool
                {
                    tool_shapes.insert(
                        crate::types::starlark_tool_slot_name(idx),
                        ToolMeta {
                            name: name.clone(),
                            mode: *mode,
                            shape: shape.0.clone(),
                        },
                    );
                }
            }
            for (idx, child_val) in m.child_chart_slots.iter().copied().enumerate() {
                if let Some(meta) = extract_child_meta(child_val) {
                    let slot_name = crate::types::starlark_statechart_slot_name(idx);
                    let cid = meta.id.clone();
                    child_values.insert(slot_name.clone(), child_val);
                    child_values.entry(cid.clone()).or_insert(child_val);
                    child_charts.insert(slot_name, meta);
                    if let Some(meta2) = extract_child_meta(child_val) {
                        child_charts.entry(cid).or_insert(meta2);
                    }
                }
            }
            if let Some(ctx_schema) = &ir.schema.context {
                context_fields = record_fields_from_shape(&ctx_schema.shape);
            } else if let Some(ctx_rec) = m.initial_record_context {
                context_fields = extract_record_fields_from_value(ctx_rec);
            }
        } else if let Some(m) = machine_val.downcast_ref::<FrozenStarlarkMachine>() {
            for (idx, tool) in m.tool_slots.iter().enumerate() {
                if let AgentToolDataGen::Artifact {
                    name, mode, shape, ..
                } = tool
                {
                    tool_shapes.insert(
                        crate::types::starlark_tool_slot_name(idx),
                        ToolMeta {
                            name: name.clone(),
                            mode: *mode,
                            shape: shape.0.clone(),
                        },
                    );
                }
            }
            for (idx, child_val) in m.child_chart_slots.iter().copied().enumerate() {
                let cv = child_val.to_value();
                if let Some(meta) = extract_child_meta(cv) {
                    let slot_name = crate::types::starlark_statechart_slot_name(idx);
                    let cid = meta.id.clone();
                    child_values.insert(slot_name.clone(), cv);
                    child_values.entry(cid.clone()).or_insert(cv);
                    child_charts.insert(slot_name, meta);
                    if let Some(meta2) = extract_child_meta(cv) {
                        child_charts.entry(cid).or_insert(meta2);
                    }
                }
            }
            if let Some(ctx_schema) = &ir.schema.context {
                context_fields = record_fields_from_shape(&ctx_schema.shape);
            } else if let Some(ctx_rec) = m.initial_record_context {
                context_fields = extract_record_fields_from_value(ctx_rec.to_value());
            }
        }

        Self {
            ir,
            states,
            parent_of,
            invokes,
            handled_events,
            tool_shapes,
            context_fields,
            child_charts,
            child_values,
        }
    }

    fn has_llm_or_batch(&self) -> bool {
        self.invokes
            .iter()
            .any(|inv| inv.kind == Some(InvokeKind::Llm) || inv.is_batch)
    }

    fn matching_invokes(&self, key: &StubKey) -> Vec<&IndexedInvoke<'a>> {
        match key {
            StubKey::State(sid) => {
                let s = sid.as_str();
                self.invokes
                    .iter()
                    .filter(|inv| inv.state_id == s)
                    .collect()
            }
            StubKey::TargetId(id) => self
                .invokes
                .iter()
                .filter(|inv| {
                    inv.state_id == *id
                        || inv.invoke_id.as_deref() == Some(id.as_str())
                        || inv.agent_id.as_deref() == Some(id.as_str())
                        || inv.parent_state.as_deref() == Some(id.as_str())
                        || inv.state_id == format!("{id}_run")
                })
                .collect(),
            StubKey::Scoped { state, target_id } => {
                let st = state.as_str();
                let tid = target_id.as_str();
                self.invokes
                    .iter()
                    .filter(|inv| {
                        let under_state = inv.state_id == st
                            || inv.parent_state.as_deref() == Some(st)
                            || inv.grandparent_state.as_deref() == Some(st)
                            || self.is_descendant_of(&inv.state_id, st);
                        let matches_target = inv.invoke_id.as_deref() == Some(tid)
                            || inv.agent_id.as_deref() == Some(tid)
                            || inv.parent_state.as_deref() == Some(tid)
                            || inv.state_id == tid
                            || inv.state_id == format!("{tid}_run");
                        under_state && matches_target
                    })
                    .collect()
            }
            StubKey::McpTool { server, tool } => self
                .invokes
                .iter()
                .filter(|inv| {
                    inv.kind == Some(InvokeKind::Mcp)
                        && inv.mcp_server_id.as_deref() == Some(server.as_str())
                        && inv.mcp_tool.as_deref() == Some(tool.as_str())
                })
                .collect(),
        }
    }

    fn is_descendant_of(&self, state: &str, ancestor: &str) -> bool {
        let mut cur = state;
        while let Some(p) = self.parent_of.get(cur) {
            if p == ancestor {
                return true;
            }
            cur = p.as_str();
        }
        false
    }
}

fn collect_machine_index<'a>(
    parent: Option<&str>,
    states: &'a indexmap::IndexMap<StateId, StateNodeDef>,
    state_map: &mut HashMap<String, &'a StateNodeDef>,
    parent_of: &mut HashMap<String, String>,
    invokes: &mut Vec<IndexedInvoke<'a>>,
    handled_events: &mut HashSet<String>,
) {
    for (sid, node) in states {
        let s = sid.as_str().to_owned();
        state_map.insert(s.clone(), node);
        if let Some(p) = parent {
            parent_of.insert(s.clone(), p.to_owned());
        }
        let grandparent = parent.and_then(|p| parent_of.get(p).cloned());

        for tr in node.on() {
            handled_events.insert(tr.event.clone());
        }

        for inv in node.invoke() {
            let kind = InvokeKind::from_service_ref(&inv.src);
            let is_batch = inv.src.builtin() == Some(BuiltinService::Batch);
            let agent_id = inv
                .input
                .get("agent")
                .and_then(|a| a.get("id"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            let mcp_server_id = inv
                .input
                .get("server")
                .and_then(|sv| sv.get("id"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            let mcp_tool = inv
                .input
                .get("tool")
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            invokes.push(IndexedInvoke {
                state_id: s.clone(),
                parent_state: parent.map(str::to_owned),
                grandparent_state: grandparent.clone(),
                kind,
                is_batch,
                invoke_id: inv.id.clone(),
                agent_id,
                mcp_server_id,
                mcp_tool,
                invoke_def: inv,
            });
        }

        if let Some(ch) = node.children() {
            collect_machine_index(
                Some(&s),
                ch,
                state_map,
                parent_of,
                invokes,
                handled_events,
            );
        }
    }
}

fn record_fields_from_shape(shape: &TypeShape) -> Option<HashMap<String, TypeShape>> {
    let TypeShape::Record(fields) = shape else {
        return None;
    };
    Some(
        fields
            .iter()
            .map(|f| (f.name.clone(), f.shape.clone()))
            .collect(),
    )
}

fn extract_record_fields_from_value(val: Value<'_>) -> Option<HashMap<String, TypeShape>> {
    Record::from_value(val)?;
    let json = val.to_json_value().ok()?;
    let obj = json.as_object()?;
    let mut map = HashMap::with_capacity(obj.len());
    for (name, field_val) in obj {
        let shape = infer_shape_from_initial_json(field_val);
        map.insert(name.clone(), shape);
    }
    Some(map)
}

fn infer_shape_from_initial_json(val: &JsonValue) -> TypeShape {
    match val {
        JsonValue::Null => TypeShape::Any, // Optional field initialized to None
        JsonValue::Bool(_) => TypeShape::Union(vec![TypeShape::Bool, TypeShape::Null]),
        JsonValue::Number(n) => {
            if n.is_i64() || n.is_u64() {
                TypeShape::Union(vec![TypeShape::Int, TypeShape::Null])
            } else {
                TypeShape::Union(vec![TypeShape::Float, TypeShape::Null])
            }
        }
        JsonValue::String(_) => TypeShape::Union(vec![TypeShape::Str, TypeShape::Null]),
        JsonValue::Array(_) => TypeShape::Union(vec![TypeShape::List(Box::new(TypeShape::Any)), TypeShape::Null]),
        JsonValue::Object(_) => TypeShape::Union(vec![TypeShape::Dict(Box::new(TypeShape::Any)), TypeShape::Null]),
    }
}

/// Extracts `MachineDef` reference from either a mutable or frozen `StateChart` value.
fn extract_machine_ir<'v>(machine_val: Value<'v>) -> anyhow::Result<&'v MachineDef> {
    if let Some(m) = machine_val.downcast_ref::<StarlarkMachine<'v>>() {
        return Ok(&m.ir.0);
    }
    if let Some(m) = machine_val.downcast_ref::<FrozenStarlarkMachine>() {
        return Ok(&m.ir.0);
    }
    bail!(
        "suite `machine` must be a `StateChart`, got `{}`",
        machine_val.get_type()
    )
}

/// Builds and statically validates a `StarlarkTestSuite` from `@starness/test`'s `suite(...)`.
pub fn build_and_validate_test_suite<'v>(
    machine_val: Value<'v>,
    stubs_val: Value<'v>,
    scenarios_val: Value<'v>,
) -> anyhow::Result<StarlarkTestSuite<'v>> {
    let ir = extract_machine_ir(machine_val)?;
    let idx = MachineIndex::build(machine_val, ir);
    let mut callbacks: Vec<Value<'v>> = Vec::new();

    let base_stubs = parse_stub_list(stubs_val, &idx, &mut callbacks, "suite")?;

    let scenarios_list = ListRef::from_value(scenarios_val)
        .ok_or_else(|| anyhow::anyhow!("suite `scenarios` must be a list"))?;
    let mut scenarios = Vec::with_capacity(scenarios_list.len());
    let mut seen_names = HashSet::new();

    for sc_val in scenarios_list.iter() {
        let sc = parse_scenario(sc_val, &idx, &mut callbacks)?;
        if !seen_names.insert(sc.name.clone()) {
            bail!("duplicate scenario name `{}` in suite", sc.name);
        }
        scenarios.push(sc);
    }

    Ok(StarlarkTestSuite {
        machine: machine_val,
        spec: TestSuiteDataHolder(TestSuiteSpecData {
            base_stubs,
            scenarios,
        }),
        callbacks,
    })
}

fn dict_get<'v>(dict: &DictRef<'v>, key: &str) -> Option<Value<'v>> {
    dict.get_str(key).filter(|v| !v.is_none())
}

fn parse_target_key(
    target_val: Value<'_>,
    tool_opt: Option<&str>,
    is_mcp: bool,
) -> anyhow::Result<StubKey> {
    if let Some(sid) = target_val.downcast_ref::<StarlarkStateId>() {
        if is_mcp && let Some(tool) = tool_opt {
            return Ok(StubKey::McpTool {
                server: sid.0.as_str().to_owned(),
                tool: tool.to_owned(),
            });
        }
        return Ok(StubKey::State(sid.0.clone()));
    }
    if let Some(raw) = target_val.unpack_str() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("stub target string must not be empty");
        }
        if is_mcp && let Some(tool) = tool_opt {
            return Ok(StubKey::McpTool {
                server: trimmed.to_owned(),
                tool: tool.to_owned(),
            });
        }
        // Support `"S.reviewing.claude"` or `"reviewing.claude"` scoped addressing.
        let stripped = trimmed.strip_prefix("S.").unwrap_or(trimmed);
        if let Some((state_part, target_part)) = stripped.split_once('.')
            && !state_part.is_empty()
            && !target_part.is_empty()
        {
            return Ok(StubKey::Scoped {
                state: StateId::new(state_part),
                target_id: target_part.to_owned(),
            });
        }
        return Ok(StubKey::TargetId(trimmed.to_owned()));
    }
    bail!(
        "stub target must be a `StateId` or `str`, got `{}`",
        target_val.get_type()
    )
}

fn parse_stub_list<'v>(
    val: Value<'v>,
    idx: &MachineIndex<'_, 'v>,
    callbacks: &mut Vec<Value<'v>>,
    owner_label: &str,
) -> anyhow::Result<BTreeMap<StubKey, StubSpec>> {
    let list = ListRef::from_value(val)
        .ok_or_else(|| anyhow::anyhow!("{owner_label} `stubs` must be a list"))?;
    let mut map = BTreeMap::new();
    for item in list.iter() {
        let spec = parse_stub_entry(item, None, idx, callbacks, owner_label)?;
        // Last registration for the same StubKey wins.
        map.insert(spec.key.clone(), spec);
    }
    Ok(map)
}

fn parse_stub_entry<'v>(
    val: Value<'v>,
    inherited_target: Option<Value<'v>>,
    idx: &MachineIndex<'_, 'v>,
    callbacks: &mut Vec<Value<'v>>,
    owner_label: &str,
) -> anyhow::Result<StubSpec> {
    let dict = DictRef::from_value(val)
        .ok_or_else(|| anyhow::anyhow!("{owner_label}: stub entry must be a stub descriptor"))?;
    let tag = dict_get(&dict, "__kind")
        .and_then(|v| v.unpack_str())
        .ok_or_else(|| anyhow::anyhow!("{owner_label}: invalid stub descriptor (missing __kind)"))?;

    if tag == "sequence" {
        let target_val = dict_get(&dict, "target")
            .ok_or_else(|| anyhow::anyhow!("{owner_label}: stub_sequence missing `target`"))?;
        let items_val = dict_get(&dict, "items")
            .ok_or_else(|| anyhow::anyhow!("{owner_label}: stub_sequence missing `items`"))?;
        let items_list = ListRef::from_value(items_val)
            .ok_or_else(|| anyhow::anyhow!("{owner_label}: stub_sequence `items` must be a list"))?;
        if items_list.is_empty() {
            bail!("{owner_label}: stub_sequence `items` must not be empty");
        }
        let repeat_last = dict_get(&dict, "repeat_last")
            .and_then(|v| v.unpack_bool())
            .unwrap_or(false);

        let mut results = Vec::with_capacity(items_list.len());
        let mut seq_key: Option<StubKey> = None;
        let mut seq_kind: Option<InvokeKind> = None;

        for (i, item_val) in items_list.iter().enumerate() {
            let sub = parse_stub_entry(item_val, Some(target_val), idx, callbacks, owner_label)
                .with_context(|| format!("stub_sequence item #{i}"))?;
            if let Some(prev_kind) = seq_kind {
                if prev_kind != sub.kind {
                    bail!(
                        "{owner_label}: stub_sequence mixes `{prev_kind}` and `{}` items",
                        sub.kind
                    );
                }
            } else {
                seq_kind = Some(sub.kind);
                seq_key = Some(sub.key.clone());
            }
            match sub.plan {
                StubPlan::Static(res) => results.push(res),
                _ => bail!(
                    "{owner_label}: stub_sequence item #{i} must be a static stub (not nested sequence or respond)"
                ),
            }
        }

        let spec = StubSpec {
            key: seq_key.unwrap(),
            kind: seq_kind.unwrap(),
            plan: StubPlan::Sequence {
                items: results,
                repeat_last,
            },
        };
        return Ok(spec);
    }

    let kind = match tag {
        "decide" => InvokeKind::Decide,
        "llm" => InvokeKind::Llm,
        "acp" => InvokeKind::Acp,
        "exec" => InvokeKind::Exec,
        "mcp" => InvokeKind::Mcp,
        "http" => InvokeKind::Http,
        "statechart" => InvokeKind::StateChart,
        other => bail!("{owner_label}: unknown stub kind `{other}`"),
    };

    let target_val = dict_get(&dict, "target")
        .or(inherited_target)
        .ok_or_else(|| anyhow::anyhow!("{owner_label}: stub_{kind} missing `target`"))?;
    let tool_opt = dict_get(&dict, "tool").and_then(|v| v.unpack_str());

    if kind == InvokeKind::Mcp && target_val.unpack_str().is_some() && tool_opt.is_none() {
        bail!(
            "{owner_label}: stub_mcp with server string target requires `tool = \"...\"`"
        );
    }

    let key = parse_target_key(target_val, tool_opt, kind == InvokeKind::Mcp)?;

    let mut child_stubs = Vec::new();
    let plan = if let Some(resp_fn) = dict_get(&dict, "respond") {
        let slot = callbacks.len();
        callbacks.push(resp_fn);
        StubPlan::Dynamic {
            callback_slot: slot,
        }
    } else if let Some(err_val) = dict_get(&dict, "error") {
        StubPlan::Static(Err(parse_stub_error(err_val)?))
    } else {
        let mut payload = parse_stub_payload(kind, &dict, owner_label)?;
        if let StubPayload::StateChart(ref mut st) = payload
            && st.real_statechart
            && let Some(stubs_val) = dict_get(&dict, "stubs")
            && let Some(stubs_list) = ListRef::from_value(stubs_val)
            && !stubs_list.is_empty()
        {
            // Find the target child machine to statically validate nested `stubs = [...]`.
            let matching = idx.matching_invokes(&key);
            if let Some(inv) = matching.first() {
                let slot_key = inv
                    .invoke_def
                    .input
                    .get("chart")
                    .and_then(|c| c.get(INVOKE_STATECHART_SLOT_KEY))
                    .and_then(JsonValue::as_str);
                let ref_id = inv
                    .invoke_def
                    .input
                    .get(INVOKE_STATECHART_REF_KEY)
                    .and_then(JsonValue::as_str);
                if let Some(child_val) = slot_key
                    .and_then(|k| idx.child_values.get(k))
                    .or_else(|| ref_id.and_then(|k| idx.child_values.get(k)))
                    .copied()
                {
                    let child_ir = if let Some(m) = child_val.downcast_ref::<StarlarkMachine<'v>>() {
                        Some(&m.ir.0)
                    } else {
                        child_val
                            .downcast_ref::<FrozenStarlarkMachine>()
                            .map(|m| &m.ir.0)
                    };
                    if let Some(child_ir) = child_ir {
                        let child_idx = MachineIndex::build(child_val, child_ir);
                        for (i, item) in stubs_list.iter().enumerate() {
                            let child_label = format!("{owner_label} (child `{}` stub #{i})", child_ir.id);
                            let child_spec =
                                parse_stub_entry(item, None, &child_idx, callbacks, &child_label)?;
                            child_stubs.push(child_spec);
                        }
                    }
                }
            }
            st.child_stubs = child_stubs;
        }
        StubPlan::Static(Ok(payload))
    };

    let spec = StubSpec { key, kind, plan };
    validate_stub_against_machine(&spec, idx, owner_label)?;
    Ok(spec)
}

fn parse_stub_error(val: Value<'_>) -> anyhow::Result<StubError> {
    if let Some(msg) = val.unpack_str() {
        return Ok(StubError {
            code: "STUB_ERROR".to_owned(),
            message: msg.to_owned(),
            details: None,
        });
    }
    let json = val
        .to_json_value()
        .map_err(|e| anyhow::anyhow!("invalid stub `error` value: {e:#}"))?;
    if let Some(obj) = json.as_object() {
        let code = obj
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or("STUB_ERROR")
            .to_owned();
        let message = obj
            .get("message")
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| json.to_string());
        let details = obj.get("details").cloned().or_else(|| Some(json.clone()));
        return Ok(StubError {
            code,
            message,
            details,
        });
    }
    Ok(StubError {
        code: "STUB_ERROR".to_owned(),
        message: json.to_string(),
        details: Some(json),
    })
}

fn parse_stub_payload(
    kind: InvokeKind,
    dict: &DictRef<'_>,
    owner_label: &str,
) -> anyhow::Result<StubPayload> {
    match kind {
        InvokeKind::Decide => {
            let mut answers = BTreeMap::new();
            if let Some(ans_val) = dict_get(dict, "answers") {
                let ans_dict = DictRef::from_value(ans_val).ok_or_else(|| {
                    anyhow::anyhow!("{owner_label}: stub_decision `answers` must be a dict")
                })?;
                for (k, v) in ans_dict.iter() {
                    let q_key = k.unpack_str().ok_or_else(|| {
                        anyhow::anyhow!("{owner_label}: stub_decision answer key must be a str")
                    })?;
                    let parsed = parse_decision_answer_val(v, q_key, owner_label)?;
                    answers.insert(q_key.to_owned(), parsed);
                }
            }
            Ok(StubPayload::Decide(DecideStubOutput { answers }))
        }
        InvokeKind::Llm => {
            let text = dict_get(dict, "text")
                .and_then(|v| v.unpack_str())
                .unwrap_or("")
                .to_owned();
            let structured = match dict_get(dict, "output") {
                Some(v) => Some(
                    v.to_json_value()
                        .map_err(|e| anyhow::anyhow!("{owner_label}: stub_llm `output`: {e:#}"))?,
                ),
                None => None,
            };
            let mut tool_calls = Vec::new();
            if let Some(tc_val) = dict_get(dict, "tool_calls") {
                let tc_json = tc_val
                    .to_json_value()
                    .map_err(|e| anyhow::anyhow!("{owner_label}: stub_llm `tool_calls`: {e:#}"))?;
                if let Some(arr) = tc_json.as_array() {
                    for (idx, item) in arr.iter().enumerate() {
                        let obj = item.as_object().ok_or_else(|| {
                            anyhow::anyhow!(
                                "{owner_label}: stub_llm `tool_calls[{idx}]` must be a dict"
                            )
                        })?;
                        let id = obj
                            .get("id")
                            .and_then(JsonValue::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("call_{idx}"));
                        let name = obj
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "{owner_label}: stub_llm `tool_calls[{idx}]` missing `name`"
                                )
                            })?
                            .to_owned();
                        let args = obj
                            .get("args")
                            .or_else(|| obj.get("arguments"))
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({}));
                        tool_calls.push(ToolCallVal { id, name, args });
                    }
                }
            }
            let usage = match dict_get(dict, "usage") {
                Some(u) if !u.is_none() => parse_stub_usage(u, &format!("{owner_label}: stub_llm"))?,
                _ => StubUsage::default(),
            };
            Ok(StubPayload::Llm(LlmStubOutput {
                text,
                structured,
                tool_calls,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_tokens: usage.cached_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                reported_cost_usd: usage.reported_cost_usd,
            }))
        }
        InvokeKind::Acp => {
            let text = dict_get(dict, "text")
                .and_then(|v| v.unpack_str())
                .unwrap_or("")
                .to_owned();
            let mut artifacts = BTreeMap::new();
            if let Some(arts_val) = dict_get(dict, "artifacts") {
                let arts_dict = DictRef::from_value(arts_val).ok_or_else(|| {
                    anyhow::anyhow!("{owner_label}: stub_agent `artifacts` must be a dict")
                })?;
                for (k, v) in arts_dict.iter() {
                    let a_key = k.unpack_str().ok_or_else(|| {
                        anyhow::anyhow!("{owner_label}: stub_agent artifact key must be a str")
                    })?;
                    let a_json = v.to_json_value().map_err(|e| {
                        anyhow::anyhow!(
                            "{owner_label}: stub_agent artifact `{a_key}` serialization failed: {e:#}"
                        )
                    })?;
                    artifacts.insert(a_key.to_owned(), a_json);
                }
            }
            let usage = match dict_get(dict, "usage") {
                Some(u) if !u.is_none() => {
                    Some(parse_stub_usage(u, &format!("{owner_label}: stub_agent"))?)
                }
                _ => None,
            };
            Ok(StubPayload::Acp(AcpStubOutput {
                text,
                artifacts,
                usage,
            }))
        }
        InvokeKind::Exec => {
            let exit_code = dict_get(dict, "exit_code")
                .and_then(|v| v.unpack_i32())
                .unwrap_or(0);
            let stdout = dict_get(dict, "stdout")
                .and_then(|v| v.unpack_str())
                .unwrap_or("")
                .to_owned();
            let stderr = dict_get(dict, "stderr")
                .and_then(|v| v.unpack_str())
                .unwrap_or("")
                .to_owned();
            Ok(StubPayload::Exec(ExecStubOutput {
                exit_code,
                stdout,
                stderr,
            }))
        }
        InvokeKind::Mcp => {
            let result = match dict_get(dict, "result") {
                Some(v) => v
                    .to_json_value()
                    .map_err(|e| anyhow::anyhow!("{owner_label}: stub_mcp `result`: {e:#}"))?,
                None => serde_json::json!({}),
            };
            let is_error = dict_get(dict, "is_error")
                .and_then(|v| v.unpack_bool())
                .unwrap_or(false);
            Ok(StubPayload::Mcp(McpStubOutput { result, is_error }))
        }
        InvokeKind::Http => {
            let status_i = dict_get(dict, "status")
                .and_then(|v| v.unpack_i32())
                .unwrap_or(200);
            let status = u16::try_from(status_i)
                .map_err(|_| anyhow::anyhow!("{owner_label}: invalid HTTP status `{status_i}`"))?;
            let json = match dict_get(dict, "json") {
                Some(v) => Some(
                    v.to_json_value()
                        .map_err(|e| anyhow::anyhow!("{owner_label}: stub_http `json`: {e:#}"))?,
                ),
                None => None,
            };
            let body = dict_get(dict, "body")
                .and_then(|v| v.unpack_str())
                .unwrap_or("")
                .to_owned();
            let mut headers = BTreeMap::new();
            if let Some(h_val) = dict_get(dict, "headers") {
                let h_dict = DictRef::from_value(h_val).ok_or_else(|| {
                    anyhow::anyhow!("{owner_label}: stub_http `headers` must be a dict")
                })?;
                for (k, v) in h_dict.iter() {
                    let hk = k.unpack_str().ok_or_else(|| {
                        anyhow::anyhow!("{owner_label}: stub_http header key must be a str")
                    })?;
                    let hv = v.unpack_str().ok_or_else(|| {
                        anyhow::anyhow!("{owner_label}: stub_http header value must be a str")
                    })?;
                    headers.insert(hk.to_owned(), hv.to_owned());
                }
            }
            Ok(StubPayload::Http(HttpStubOutput {
                status,
                headers,
                body,
                json,
            }))
        }
        InvokeKind::StateChart => {
            let final_state = dict_get(dict, "final_state")
                .and_then(|v| v.unpack_str())
                .unwrap_or("done")
                .to_owned();
            let output = match dict_get(dict, "output") {
                Some(v) if !v.is_none() => v.to_json_value().map_err(|e| {
                    anyhow::anyhow!("{owner_label}: stub_statechart `output`: {e:#}")
                })?,
                _ => JsonValue::Null,
            };
            let context = match dict_get(dict, "context") {
                Some(v) if !v.is_none() => Some(v.to_json_value().map_err(|e| {
                    anyhow::anyhow!("{owner_label}: stub_statechart `context`: {e:#}")
                })?),
                _ => None,
            };
            let usage = match dict_get(dict, "usage") {
                Some(u) if !u.is_none() => Some(parse_stub_usage(u, owner_label)?),
                _ => None,
            };
            let real_statechart = dict_get(dict, "real_statechart")
                .and_then(|v| v.unpack_bool())
                .unwrap_or(false);
            Ok(StubPayload::StateChart(StateChartStubOutput {
                final_state,
                output,
                context,
                usage,
                real_statechart,
                child_stubs: Vec::new(),
            }))
        }
    }
}

fn parse_stub_usage(u: Value<'_>, owner_label: &str) -> anyhow::Result<StubUsage> {
    let uj = u
        .to_json_value()
        .map_err(|e| anyhow::anyhow!("{owner_label} `usage`: {e:#}"))?;
    let input_tokens = uj
        .get("input_tokens")
        .or_else(|| uj.get("prompt_tokens"))
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let output_tokens = uj
        .get("output_tokens")
        .or_else(|| uj.get("completion_tokens"))
        .and_then(JsonValue::as_u64)
        .unwrap_or(0);
    let cached_tokens = uj
        .get("cached_tokens")
        .or_else(|| uj.get("cache_read_tokens"))
        .and_then(JsonValue::as_u64);
    let cache_write_tokens = uj
        .get("cache_write_tokens")
        .or_else(|| uj.get("cache_creation_tokens"))
        .and_then(JsonValue::as_u64);
    let reasoning_tokens = uj.get("reasoning_tokens").and_then(JsonValue::as_u64);
    let reported_cost_usd = uj
        .get("reported_cost_usd")
        .or_else(|| uj.get("cost_usd"))
        .or_else(|| uj.get("cost"))
        .and_then(JsonValue::as_f64);
    Ok(StubUsage {
        input_tokens,
        output_tokens,
        cached_tokens,
        cache_write_tokens,
        reasoning_tokens,
        reported_cost_usd,
    })
}

fn parse_decision_answer_val(
    v: Value<'_>,
    q_key: &str,
    owner_label: &str,
) -> anyhow::Result<DecisionAnswerVal> {
    if let Some(d) = DictRef::from_value(v)
        && dict_get(&d, "__decision_answer").is_some()
    {
        let answer = dict_get(&d, "answer")
            .map(|av| av.to_json_value())
            .transpose()
            .map_err(|e| anyhow::anyhow!("{owner_label}: decision_answer `{q_key}`: {e:#}"))?
            .unwrap_or(JsonValue::Null);
        let prob_val = dict_get(&d, "prob")
            .map(|pv| pv.to_json_value())
            .transpose()
            .map_err(|e| anyhow::anyhow!("{owner_label}: decision_answer `{q_key}` prob: {e:#}"))?;
        let prob = prob_val
            .as_ref()
            .and_then(JsonValue::as_f64)
            .unwrap_or(1.0);
        if !(0.0..=1.0).contains(&prob) {
            bail!(
                "{owner_label}: decision_answer `{q_key}` prob must be in [0.0, 1.0], got {prob}"
            );
        }
        let rationale = dict_get(&d, "rationale")
            .and_then(|rv| rv.unpack_str())
            .unwrap_or("")
            .to_owned();
        let refused = dict_get(&d, "refused")
            .and_then(|rv| rv.unpack_bool())
            .unwrap_or(false);
        let confidence = dict_get(&d, "confidence")
            .map(|cv| cv.to_json_value())
            .transpose()
            .map_err(|e| {
                anyhow::anyhow!("{owner_label}: decision_answer `{q_key}` confidence: {e:#}")
            })?
            .and_then(|j| j.as_f64());
        if let Some(c) = confidence
            && !(0.0..=1.0).contains(&c)
        {
            bail!(
                "{owner_label}: decision_answer `{q_key}` confidence must be in [0.0, 1.0], got {c}"
            );
        }
        return Ok(DecisionAnswerVal {
            answer,
            prob,
            rationale,
            refused,
            confidence,
        });
    }

    // Shorthand: bool, str, enum variant, int, float
    let answer = v
        .to_json_value()
        .map_err(|e| anyhow::anyhow!("{owner_label}: decision answer `{q_key}`: {e:#}"))?;
    Ok(DecisionAnswerVal {
        answer,
        prob: 1.0,
        rationale: String::new(),
        refused: false,
        confidence: None,
    })
}

fn parse_scenario<'v>(
    val: Value<'v>,
    idx: &MachineIndex<'_, 'v>,
    callbacks: &mut Vec<Value<'v>>,
) -> anyhow::Result<ScenarioSpec> {
    let dict = DictRef::from_value(val)
        .ok_or_else(|| anyhow::anyhow!("scenario entry must be a scenario descriptor"))?;
    let name = dict_get(&dict, "name")
        .and_then(|v| v.unpack_str())
        .ok_or_else(|| anyhow::anyhow!("scenario missing `name`"))?
        .to_owned();
    let label = format!("scenario `{name}`");

    let mut context_overrides = BTreeMap::new();
    if let Some(ctx_val) = dict_get(&dict, "context") {
        let ctx_json = ctx_val
            .to_json_value()
            .map_err(|e| anyhow::anyhow!("{label}: invalid `context` override: {e:#}"))?;
        let obj = ctx_json
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("{label}: `context` must be a dict or record"))?;
        for (k, v) in obj {
            validate_context_field(idx, k, v, &label)?;
            context_overrides.insert(k.clone(), v.clone());
        }
    }

    let stubs = match dict_get(&dict, "stubs") {
        Some(s) => parse_stub_list(s, idx, callbacks, &label)?,
        None => BTreeMap::new(),
    };

    let mut steps = Vec::new();
    if let Some(steps_val) = dict_get(&dict, "steps") {
        let list = ListRef::from_value(steps_val)
            .ok_or_else(|| anyhow::anyhow!("{label}: `steps` must be a list"))?;
        for st_val in list.iter() {
            steps.push(parse_step(st_val, idx, &label)?);
        }
    }

    let mut expectations = Vec::new();
    if let Some(exp_val) = dict_get(&dict, "expect") {
        let list = ListRef::from_value(exp_val)
            .ok_or_else(|| anyhow::anyhow!("{label}: `expect` must be a list"))?;
        for ex_val in list.iter() {
            expectations.push(parse_expectation(ex_val, idx, callbacks, &label)?);
        }
    }

    let max_transitions = dict_get(&dict, "max_transitions")
        .and_then(|v| v.unpack_i32())
        .unwrap_or(256);
    if max_transitions <= 0 {
        bail!("{label}: `max_transitions` must be > 0, got {max_transitions}");
    }

    Ok(ScenarioSpec {
        name,
        context_overrides,
        stubs,
        steps,
        expectations,
        max_transitions: max_transitions as usize,
    })
}

fn parse_step(
    val: Value<'_>,
    idx: &MachineIndex<'_, '_>,
    owner_label: &str,
) -> anyhow::Result<ScenarioStep> {
    let dict = DictRef::from_value(val)
        .ok_or_else(|| anyhow::anyhow!("{owner_label}: step must be a step descriptor"))?;
    let kind = dict_get(&dict, "__step")
        .and_then(|v| v.unpack_str())
        .ok_or_else(|| anyhow::anyhow!("{owner_label}: invalid step descriptor"))?;

    match kind {
        "send_event" => {
            let ev_val = dict_get(&dict, "event")
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: send_event missing `event`"))?;
            let ev_json = ev_val
                .to_json_value()
                .map_err(|e| anyhow::anyhow!("{owner_label}: send_event `event`: {e:#}"))?;
            let event = ev_json
                .as_str()
                .ok_or_else(|| {
                    anyhow::anyhow!("{owner_label}: send_event `event` must be a string or enum variant")
                })?
                .to_owned();
            if !idx.handled_events.contains(&event) {
                bail!(
                    "{owner_label}: send_event(`{event}`) is never handled by any `on` transition in machine `{}`",
                    idx.ir.id
                );
            }
            let payload = match dict_get(&dict, "payload") {
                Some(p) => p
                    .to_json_value()
                    .map_err(|e| anyhow::anyhow!("{owner_label}: send_event `payload`: {e:#}"))?,
                None => serde_json::json!({}),
            };
            Ok(ScenarioStep::SendEvent { event, payload })
        }
        "advance_time" => {
            let dur_val = dict_get(&dict, "duration")
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: advance_time missing `duration`"))?;
            let ms = parse_duration_ms(dur_val)?;
            Ok(ScenarioStep::AdvanceTimeMs(ms))
        }
        "assert_state" => {
            let st_val = dict_get(&dict, "state")
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_state missing `state`"))?;
            let states = parse_state_id_or_list(st_val, idx, owner_label, "assert_state")?;
            Ok(ScenarioStep::AssertActiveStates(states))
        }
        other => bail!("{owner_label}: unknown step kind `{other}`"),
    }
}

fn parse_expectation<'v>(
    val: Value<'v>,
    idx: &MachineIndex<'_, '_>,
    callbacks: &mut Vec<Value<'v>>,
    owner_label: &str,
) -> anyhow::Result<Expectation> {
    let dict = DictRef::from_value(val)
        .ok_or_else(|| anyhow::anyhow!("{owner_label}: expectation must be an expectation descriptor"))?;
    let kind = dict_get(&dict, "__expect")
        .and_then(|v| v.unpack_str())
        .ok_or_else(|| anyhow::anyhow!("{owner_label}: invalid expectation descriptor"))?;

    match kind {
        "terminal" => {
            let st = parse_single_state_id(
                dict_get(&dict, "state")
                    .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_terminal missing `state`"))?,
                idx,
                owner_label,
                "assert_terminal",
            )?;
            let node = idx.states[st.as_str()];
            if !matches!(node.kind, StateKind::Final { .. }) {
                bail!(
                    "{owner_label}: assert_terminal(`{st}`) targets non-final state `{st}` in machine `{}`",
                    idx.ir.id
                );
            }
            Ok(Expectation::Terminal(st))
        }
        "quiescent" => {
            let st = parse_single_state_id(
                dict_get(&dict, "state")
                    .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_quiescent missing `state`"))?,
                idx,
                owner_label,
                "assert_quiescent",
            )?;
            Ok(Expectation::Quiescent(st))
        }
        "visited" => {
            let st_val = dict_get(&dict, "states")
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_visited missing `states`"))?;
            let states = parse_state_id_or_list(st_val, idx, owner_label, "assert_visited")?;
            let exact = dict_get(&dict, "exact")
                .and_then(|v| v.unpack_bool())
                .unwrap_or(false);
            Ok(Expectation::Visited { states, exact })
        }
        "not_visited" => {
            let st_val = dict_get(&dict, "states").ok_or_else(|| {
                anyhow::anyhow!("{owner_label}: assert_not_visited missing `states`")
            })?;
            let states = parse_state_id_or_list(st_val, idx, owner_label, "assert_not_visited")?;
            Ok(Expectation::NotVisited(states))
        }
        "context" => {
            let fields_val = dict_get(&dict, "fields")
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_context missing `fields`"))?;
            let fields_json = fields_val
                .to_json_value()
                .map_err(|e| anyhow::anyhow!("{owner_label}: assert_context: {e:#}"))?;
            let obj = fields_json
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_context expects keyword fields"))?;
            let mut fields = BTreeMap::new();
            for (k, v) in obj {
                validate_context_field(idx, k, v, owner_label)?;
                fields.insert(k.clone(), v.clone());
            }
            Ok(Expectation::ContextFields(fields))
        }
        "context_where" => {
            let pred = dict_get(&dict, "pred")
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_context_where missing `pred`"))?;
            let label = dict_get(&dict, "label")
                .and_then(|v| v.unpack_str())
                .unwrap_or("")
                .to_owned();
            let slot = callbacks.len();
            callbacks.push(pred);
            Ok(Expectation::ContextPredicate {
                label,
                callback_slot: slot,
            })
        }
        "output" => {
            let expected = dict_get(&dict, "expected")
                .map(|v| v.to_json_value())
                .transpose()
                .map_err(|e| anyhow::anyhow!("{owner_label}: assert_output: {e:#}"))?
                .unwrap_or(JsonValue::Null);
            Ok(Expectation::Output(expected))
        }
        "invoked" => {
            let target_val = dict_get(&dict, "target")
                .ok_or_else(|| anyhow::anyhow!("{owner_label}: assert_invoked missing `target`"))?;
            let tool_opt = dict_get(&dict, "tool").and_then(|v| v.unpack_str());
            let key = parse_target_key(target_val, tool_opt, tool_opt.is_some())?;
            validate_invoked_key(&key, idx, owner_label)?;
            let times = match dict_get(&dict, "times") {
                Some(t) => {
                    let n = t.unpack_i32().ok_or_else(|| {
                        anyhow::anyhow!("{owner_label}: assert_invoked `times` must be an int")
                    })?;
                    if n < 0 {
                        bail!("{owner_label}: assert_invoked `times` must be >= 0, got {n}");
                    }
                    Some(n as usize)
                }
                None => None,
            };
            let label = dict_get(&dict, "label")
                .and_then(|v| v.unpack_str())
                .unwrap_or("")
                .to_owned();
            let callback_slot = if let Some(chk) = dict_get(&dict, "check") {
                let slot = callbacks.len();
                callbacks.push(chk);
                Some(slot)
            } else {
                None
            };
            Ok(Expectation::Invoked {
                key,
                times,
                label,
                callback_slot,
            })
        }
        other => bail!("{owner_label}: unknown expectation kind `{other}`"),
    }
}

fn parse_single_state_id(
    val: Value<'_>,
    idx: &MachineIndex<'_, '_>,
    owner_label: &str,
    fn_name: &str,
) -> anyhow::Result<StateId> {
    let sid = val
        .downcast_ref::<StarlarkStateId>()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{owner_label}: {fn_name} expects a `StateId`, got `{}`",
                val.get_type()
            )
        })?
        .0
        .clone();
    if !idx.states.contains_key(sid.as_str()) {
        bail!(
            "{owner_label}: {fn_name} references undeclared state `{sid}` in machine `{}`",
            idx.ir.id
        );
    }
    Ok(sid)
}

fn parse_state_id_or_list(
    val: Value<'_>,
    idx: &MachineIndex<'_, '_>,
    owner_label: &str,
    fn_name: &str,
) -> anyhow::Result<Vec<StateId>> {
    if let Some(sid) = val.downcast_ref::<StarlarkStateId>() {
        if !idx.states.contains_key(sid.0.as_str()) {
            bail!(
                "{owner_label}: {fn_name} references undeclared state `{}` in machine `{}`",
                sid.0,
                idx.ir.id
            );
        }
        return Ok(vec![sid.0.clone()]);
    }
    if let Some(list) = ListRef::from_value(val) {
        let mut out = Vec::with_capacity(list.len());
        for item in list.iter() {
            out.push(parse_single_state_id(item, idx, owner_label, fn_name)?);
        }
        return Ok(out);
    }
    bail!(
        "{owner_label}: {fn_name} expects a `StateId` or `list[StateId]`, got `{}`",
        val.get_type()
    )
}

// ---------------------------------------------------------------------------
// Static Verification Rules (Runs in `starness check` and `starness test`)
// ---------------------------------------------------------------------------

fn validate_invoked_key(
    key: &StubKey,
    idx: &MachineIndex<'_, '_>,
    owner_label: &str,
) -> anyhow::Result<()> {
    let matches = idx.matching_invokes(key);
    if matches.is_empty() {
        // MCP server+tool or TargetId may target a dynamic `invoke_all` item or mid-turn LLM MCP call.
        if matches!(key, StubKey::McpTool { .. }) && idx.has_llm_or_batch() {
            return Ok(());
        }
        if matches!(key, StubKey::TargetId(_)) && idx.invokes.iter().any(|i| i.is_batch) {
            return Ok(());
        }
        bail!(
            "{owner_label}: assert_invoked(`{key}`) does not match any `invoke_*` site in machine `{}`",
            idx.ir.id
        );
    }
    Ok(())
}

fn validate_stub_against_machine(
    spec: &StubSpec,
    idx: &MachineIndex<'_, '_>,
    owner_label: &str,
) -> anyhow::Result<()> {
    let matches = idx.matching_invokes(&spec.key);

    if matches.is_empty() {
        // Allow MCP server+tool stubs when machine uses `invoke_llm` (mid-turn MCP tools) or `invoke_all`.
        if matches!(spec.key, StubKey::McpTool { .. }) && idx.has_llm_or_batch() {
            return Ok(());
        }
        // Allow TargetId stubs for `invoke_all` dynamic batch items.
        if matches!(spec.key, StubKey::TargetId(_)) && idx.invokes.iter().any(|i| i.is_batch) {
            return Ok(());
        }
        bail!(
            "{owner_label}: stub_{} target `{}` does not match any `invoke_*` site in machine `{}`",
            spec.kind,
            spec.key,
            idx.ir.id
        );
    }

    // Reject ambiguous unscoped TargetId if it hits multiple distinct invoke sites with different kinds
    // or multiple states (unless all are identical? Even then, warn/reject to avoid silent collisions).
    if matches!(spec.key, StubKey::TargetId(_)) && matches.len() > 1 {
        let states: Vec<&str> = matches.iter().map(|m| m.state_id.as_str()).collect();
        bail!(
            "{owner_label}: stub_{} target `{}` is ambiguous across multiple invoke states [{}]; use a StateHandle or scoped target like \"S.<parent>.<branch>\"",
            spec.kind,
            spec.key,
            states.join(", ")
        );
    }

    for inv in &matches {
        if let Some(actual_kind) = inv.kind {
            if actual_kind != spec.kind {
                bail!(
                    "{owner_label}: stub_{} target `{}` is incompatible with state `{}` which invokes `{actual_kind}`",
                    spec.kind,
                    spec.key,
                    inv.state_id
                );
            }
        } else if inv.is_batch {
            // `invoke_all` can invoke exec/http/mcp
            if !matches!(spec.kind, InvokeKind::Exec | InvokeKind::Http | InvokeKind::Mcp) {
                bail!(
                    "{owner_label}: stub_{} target `{}` is incompatible with `invoke_all` in state `{}` (expected exec, http, or mcp)",
                    spec.kind,
                    spec.key,
                    inv.state_id
                );
            }
        }

        // Validate static canned payloads against the invoke site's declared schemas.
        match &spec.plan {
            StubPlan::Static(Ok(payload)) => {
                validate_payload_for_invoke(payload, inv, idx, owner_label)?;
            }
            StubPlan::Sequence { items, .. } => {
                for payload in items.iter().flatten() {
                    validate_payload_for_invoke(payload, inv, idx, owner_label)?;
                }
            }
            StubPlan::Static(Err(_)) | StubPlan::Dynamic { .. } => {}
        }
    }

    Ok(())
}

fn validate_payload_for_invoke(
    payload: &StubPayload,
    inv: &IndexedInvoke<'_>,
    idx: &MachineIndex<'_, '_>,
    owner_label: &str,
) -> anyhow::Result<()> {
    match payload {
        StubPayload::Decide(dec) => {
            if let Some(questions) = inv.invoke_def.input.get("questions").and_then(JsonValue::as_object) {
                for (q_key, ans) in &dec.answers {
                    let Some(q_def) = questions.get(q_key) else {
                        let declared: Vec<&str> = questions.keys().map(String::as_str).collect();
                        bail!(
                            "{owner_label}: stub_decision answer key `{q_key}` is not declared on state `{}` (declared questions: [{}])",
                            inv.state_id,
                            declared.join(", ")
                        );
                    };
                    if ans.refused {
                        continue;
                    }
                    let q_kind = q_def.get("kind").and_then(JsonValue::as_str).unwrap_or("");
                    match q_kind {
                        "noul" => {
                            let valid = ans.answer.is_boolean()
                                || ans
                                    .answer
                                    .as_str()
                                    .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "yes" | "no" | "true" | "false"));
                            if !valid {
                                bail!(
                                    "{owner_label}: stub_decision question `{q_key}` is `noul`, expected bool or \"yes\"/\"no\", got `{}`",
                                    ans.answer
                                );
                            }
                        }
                        "choice" => {
                            if let Some(opts) = q_def.get("options").and_then(JsonValue::as_array) {
                                let allowed: Vec<&str> = opts
                                    .iter()
                                    .filter_map(|o| o.as_array()?.first()?.as_str())
                                    .collect();
                                let chosen = ans.answer.as_str().unwrap_or("");
                                if !allowed.contains(&chosen) {
                                    bail!(
                                        "{owner_label}: stub_decision choice `{q_key}` answer `{}` is not in declared options [{}]",
                                        ans.answer,
                                        allowed.join(", ")
                                    );
                                }
                            }
                        }
                        "score" => {
                            if let Some(levels) = q_def.get("levels").and_then(JsonValue::as_array) {
                                let allowed: Vec<&str> = levels
                                    .iter()
                                    .filter_map(|l| l.as_array()?.first()?.as_str())
                                    .collect();
                                let ok = ans.answer.is_number()
                                    || ans.answer.as_str().is_some_and(|s| allowed.contains(&s));
                                if !ok {
                                    bail!(
                                        "{owner_label}: stub_decision score `{q_key}` answer `{}` is not a number or declared level [{}]",
                                        ans.answer,
                                        allowed.join(", ")
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        StubPayload::Acp(acp) => {
            let declared_tools = declared_artifact_tools(inv, idx);
            for (art_name, art_val) in &acp.artifacts {
                let Some(tool_meta) = declared_tools.get(art_name) else {
                    let known: Vec<&str> = declared_tools.keys().map(String::as_str).collect();
                    bail!(
                        "{owner_label}: stub_agent artifact `{art_name}` is not declared as an `artifact_tool` on state `{}` (declared: [{}])",
                        inv.state_id,
                        known.join(", ")
                    );
                };
                match tool_meta.mode {
                    ArtifactMode::Append => {
                        if let Some(arr) = art_val.as_array() {
                            for (i, elem) in arr.iter().enumerate() {
                                validate_json_against_shape(elem, &tool_meta.shape).with_context(
                                    || {
                                        format!(
                                            "{owner_label}: stub_agent artifact `{art_name}[{i}]` does not match schema"
                                        )
                                    },
                                )?;
                            }
                        } else {
                            validate_json_against_shape(art_val, &tool_meta.shape).with_context(
                                || {
                                    format!(
                                        "{owner_label}: stub_agent artifact `{art_name}` does not match schema"
                                    )
                                },
                            )?;
                        }
                    }
                    ArtifactMode::Replace | ArtifactMode::Once => {
                        validate_json_against_shape(art_val, &tool_meta.shape).with_context(
                            || {
                                format!(
                                    "{owner_label}: stub_agent artifact `{art_name}` does not match schema"
                                )
                            },
                        )?;
                    }
                }
            }
        }
        StubPayload::StateChart(st) => {
            if st.real_statechart {
                return Ok(());
            }
            let slot_key = inv
                .invoke_def
                .input
                .get("chart")
                .and_then(|c| c.get(INVOKE_STATECHART_SLOT_KEY))
                .and_then(JsonValue::as_str);
            let ref_id = inv
                .invoke_def
                .input
                .get(INVOKE_STATECHART_REF_KEY)
                .and_then(JsonValue::as_str);
            if let Some(child_meta) = slot_key
                .and_then(|k| idx.child_charts.get(k))
                .or_else(|| ref_id.and_then(|k| idx.child_charts.get(k)))
            {
                if !child_meta.final_states.iter().any(|s| s == &st.final_state) {
                    bail!(
                        "{owner_label}: stub_statechart `final_state = {:?}` does not exist in child statechart `{}` (valid final states: [{}])",
                        st.final_state,
                        child_meta.id,
                        child_meta.final_states.join(", ")
                    );
                }
                if !st.output.is_null()
                    && let Some(out_shape) = child_meta.final_output_shapes.get(&st.final_state)
                {
                    validate_json_against_shape(&st.output, out_shape).with_context(|| {
                        format!(
                            "{owner_label}: stub_statechart `output` does not match child statechart `{}` final state `{}` schema",
                            child_meta.id, st.final_state
                        )
                    })?;
                }
                if let Some(ctx_val) = &st.context
                    && let Some(ctx_fields) = &child_meta.context_fields
                    && let Some(ctx_obj) = ctx_val.as_object()
                {
                    for (k, v) in ctx_obj {
                        let Some(field_shape) = ctx_fields.get(k) else {
                            let valid: Vec<&str> = ctx_fields.keys().map(String::as_str).collect();
                            bail!(
                                "{owner_label}: stub_statechart `context` has unknown field `{k}` for child statechart `{}` (valid: [{}])",
                                child_meta.id,
                                valid.join(", ")
                            );
                        };
                        validate_json_against_shape(v, field_shape).with_context(|| {
                            format!(
                                "{owner_label}: stub_statechart `context.{k}` does not match child statechart `{}` schema",
                                child_meta.id
                            )
                        })?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn declared_artifact_tools<'a>(
    inv: &IndexedInvoke<'_>,
    idx: &'a MachineIndex<'_, '_>,
) -> HashMap<String, &'a ToolMeta> {
    let mut map = HashMap::new();
    if let Some(arr) = inv.invoke_def.input.get("tools").and_then(JsonValue::as_array) {
        for item in arr {
            if let Some(slot) = item.get(INVOKE_TOOL_SLOT_KEY).and_then(JsonValue::as_str)
                && let Some(meta) = idx.tool_shapes.get(slot)
            {
                map.insert(meta.name.clone(), meta);
            }
        }
    }
    map
}

fn validate_context_field(
    idx: &MachineIndex<'_, '_>,
    field: &str,
    value: &JsonValue,
    owner_label: &str,
) -> anyhow::Result<()> {
    let Some(fields) = &idx.context_fields else {
        return Ok(());
    };
    let Some(shape) = fields.get(field) else {
        let mut known: Vec<&str> = fields.keys().map(String::as_str).collect();
        known.sort_unstable();
        bail!(
            "{owner_label}: context field `{field}` does not exist on machine `{}` context record (declared fields: [{}])",
            idx.ir.id,
            known.join(", ")
        );
    };
    validate_json_against_shape(value, shape).with_context(|| {
        format!(
            "{owner_label}: context field `{field}` value `{value}` does not match declared field type"
        )
    })
}

/// Validates a JSON value against a `TypeShape` for ahead-of-time static test checking.
pub fn validate_json_against_shape(val: &JsonValue, shape: &TypeShape) -> anyhow::Result<()> {
    match shape {
        TypeShape::Any => Ok(()),
        TypeShape::Null => {
            if val.is_null() {
                Ok(())
            } else {
                bail!("expected None/null, got `{val}`")
            }
        }
        TypeShape::Bool => {
            if val.is_boolean() {
                Ok(())
            } else {
                bail!("expected bool, got `{val}`")
            }
        }
        TypeShape::Int => {
            if val.is_i64() || val.is_u64() {
                Ok(())
            } else {
                bail!("expected int, got `{val}`")
            }
        }
        TypeShape::Float => {
            if val.is_number() {
                Ok(())
            } else {
                bail!("expected float, got `{val}`")
            }
        }
        TypeShape::Str => {
            if val.is_string() {
                Ok(())
            } else {
                bail!("expected str, got `{val}`")
            }
        }
        TypeShape::Enum(variants) => {
            let Some(s) = val.as_str() else {
                bail!("expected enum string in [{}], got `{val}`", variants.join(", "));
            };
            if variants.iter().any(|v| v == s) {
                Ok(())
            } else {
                bail!("expected one of [{}], got `{s}`", variants.join(", "))
            }
        }
        TypeShape::List(inner) => {
            let Some(arr) = val.as_array() else {
                bail!("expected list, got `{val}`");
            };
            for (i, item) in arr.iter().enumerate() {
                validate_json_against_shape(item, inner)
                    .with_context(|| format!("at index {i}"))?;
            }
            Ok(())
        }
        TypeShape::Dict(inner) => {
            let Some(obj) = val.as_object() else {
                bail!("expected dict, got `{val}`");
            };
            for (k, v) in obj {
                validate_json_against_shape(v, inner)
                    .with_context(|| format!("at key `{k}`"))?;
            }
            Ok(())
        }
        TypeShape::Union(options) => {
            for opt in options {
                if validate_json_against_shape(val, opt).is_ok() {
                    return Ok(());
                }
            }
            bail!("value `{val}` did not match any branch of union type")
        }
        TypeShape::Record(fields) => {
            let Some(obj) = val.as_object() else {
                bail!("expected record/dict, got `{val}`");
            };
            let known: HashMap<&str, &RecordFieldShape> =
                fields.iter().map(|f| (f.name.as_str(), f)).collect();
            for (k, v) in obj {
                let Some(f) = known.get(k.as_str()) else {
                    bail!("unexpected field `{k}`");
                };
                validate_json_against_shape(v, &f.shape)
                    .with_context(|| format!("in field `{k}`"))?;
            }
            for f in fields {
                if !f.has_default && !obj.contains_key(&f.name) {
                    bail!("missing required field `{}`", f.name);
                }
            }
            Ok(())
        }
        TypeShape::Named(_) => Ok(()),
    }
}
