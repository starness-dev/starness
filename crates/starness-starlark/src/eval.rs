//! `@starness/eval` — Pure-data eval suite IR, Starlark `EvalSuite` value, and ahead-of-time
//! static validator for `starness check` and `starness eval`.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;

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
use starness_ir::{MachineDef, StateId};

use crate::loader::CompiledChart;
use crate::types::{FrozenStarlarkMachine, StarlarkMachine, StarlarkStateId};

/// One scripted external event sent during an eval case (for interactive/multi-turn charts).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalEventStep {
    pub event: String,
    pub payload: JsonValue,
}

/// One inline evaluation case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCaseSpec {
    pub name: String,
    pub context: JsonValue,
    #[serde(default)]
    pub events: Vec<EvalEventStep>,
    #[serde(default)]
    pub expected: JsonValue,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Dataset source declared on `eval_suite(dataset = ...)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EvalDatasetSpec {
    Inline(Vec<EvalCaseSpec>),
    Jsonl {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instruction_key: Option<String>,
    },
    Harbor {
        path: String,
        context_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event: Option<String>,
        event_field: String,
    },
}

/// One grader attached to an `eval_suite(graders = [...])`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EvalGraderSpec {
    /// Deterministic Starlark grader function `fn(run) -> bool | float | grade_result(score, feedback)`.
    Fn {
        name: String,
        callback_idx: usize,
        weight: f64,
    },
    /// Deterministic check comparing `run.final_state` against `target` (or `expected["state"]`).
    FinalState {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<StateId>,
        weight: f64,
    },
    /// Calibrated `@starness/decide` grader.
    Decide {
        name: String,
        question: String,
        provider: JsonValue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence_callback_idx: Option<usize>,
        threshold: f64,
        weight: f64,
    },
    /// Structured `@starness/llm` rubric judge returning `{score: float, feedback: str}`.
    Llm {
        name: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_callback_idx: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_template: Option<String>,
        weight: f64,
    },
}

impl EvalGraderSpec {
    pub fn name(&self) -> &str {
        match self {
            Self::Fn { name, .. }
            | Self::FinalState { name, .. }
            | Self::Decide { name, .. }
            | Self::Llm { name, .. } => name,
        }
    }

    pub fn weight(&self) -> f64 {
        match self {
            Self::Fn { weight, .. }
            | Self::FinalState { weight, .. }
            | Self::Decide { weight, .. }
            | Self::Llm { weight, .. } => *weight,
        }
    }
}

/// Pure-data specification for a compiled `@starness/eval` suite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalSuiteSpecData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub dataset: EvalDatasetSpec,
    pub trials: u32,
    pub concurrency: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_max_cost_usd: Option<f64>,
    pub max_transitions: usize,
    pub graders: Vec<EvalGraderSpec>,
}

/// Fully compiled and statically validated `@starness/eval` suite.
#[derive(Debug, Clone)]
pub struct CompiledEvalSuite {
    pub chart: CompiledChart,
    pub spec: EvalSuiteSpecData,
    pub callbacks: Vec<OwnedFrozenValue>,
    /// Directory containing the `*_eval.star` file (used to resolve relative dataset paths).
    pub base_dir: Option<PathBuf>,
}

/// Wrapper implementing `Trace` / `Freeze` / `Allocative` for `EvalSuiteSpecData`.
#[derive(Debug, Clone, PartialEq, Allocative)]
pub struct EvalSuiteDataHolder(#[allocative(skip)] pub EvalSuiteSpecData);

unsafe impl<'v> Trace<'v> for EvalSuiteDataHolder {
    fn trace(&mut self, _tracer: &starlark::values::Tracer<'v>) {}
}

impl Freeze for EvalSuiteDataHolder {
    type Frozen = Self;
    fn freeze(self, _freezer: &Freezer) -> FreezeResult<Self::Frozen> {
        Ok(self)
    }
}

/// Typed Starlark `EvalSuite` value returned by `@starness/eval`'s `eval_suite(...)`.
#[derive(Debug, Clone, Coerce, Trace, Freeze, ProvidesStaticType, NoSerialize, Allocative)]
#[repr(C)]
pub struct StarlarkEvalSuiteGen<V> {
    pub machine: V,
    pub spec: EvalSuiteDataHolder,
    pub callbacks: Vec<V>,
}

impl<V> fmt::Display for StarlarkEvalSuiteGen<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count_desc = match &self.spec.0.dataset {
            EvalDatasetSpec::Inline(cases) => format!("cases={}", cases.len()),
            EvalDatasetSpec::Jsonl { path, .. } => format!("jsonl={path}"),
            EvalDatasetSpec::Harbor { path, .. } => format!("harbor={path}"),
        };
        write!(
            f,
            "eval_suite({count_desc}, graders={})",
            self.spec.0.graders.len()
        )
    }
}

#[starlark_value(type = "EvalSuite")]
impl<'v, V: ValueLike<'v>> StarlarkValue<'v> for StarlarkEvalSuiteGen<V>
where
    Self: ProvidesStaticType<'v>,
{
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "grader_count" => Some(heap.alloc(self.spec.0.graders.len() as i32)),
            "trials" => Some(heap.alloc(self.spec.0.trials as i32)),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["grader_count".to_owned(), "trials".to_owned()]
    }
}

starlark_complex_value!(pub StarlarkEvalSuite);

/// Parameters passed from `@starness/eval`'s `eval_suite(...)` into Rust.
pub struct EvalSuiteArgs<'v> {
    pub machine: Value<'v>,
    pub dataset: Value<'v>,
    pub trials: i32,
    pub concurrency: i32,
    pub max_cost_usd: Value<'v>,
    pub trial_max_cost_usd: Value<'v>,
    pub max_transitions: i32,
    pub graders: Value<'v>,
    pub name: Value<'v>,
}

/// Parses and statically validates an `eval_suite(...)` call at Starlark evaluation time
/// (so `starness check` catches every schema, state-target, and argument error with zero I/O).
pub fn build_and_validate_eval_suite<'v>(
    args: EvalSuiteArgs<'v>,
) -> anyhow::Result<StarlarkEvalSuite<'v>> {
    let ir: &MachineDef = if let Some(m) = args.machine.downcast_ref::<StarlarkMachine<'v>>() {
        &m.ir.0
    } else if let Some(m) = args.machine.downcast_ref::<FrozenStarlarkMachine>() {
        &m.ir.0
    } else {
        bail!(
            "eval_suite `machine` must be a `StateChart`, got `{}`",
            args.machine.get_type()
        );
    };

    if args.trials < 1 {
        bail!("eval_suite `trials` must be >= 1, got {}", args.trials);
    }
    if args.concurrency < 1 {
        bail!(
            "eval_suite `concurrency` must be >= 1, got {}",
            args.concurrency
        );
    }
    if args.max_transitions < 1 {
        bail!(
            "eval_suite `max_transitions` must be >= 1, got {}",
            args.max_transitions
        );
    }

    let max_cost_usd = parse_optional_positive_f64(args.max_cost_usd, "max_cost_usd")?;
    let trial_max_cost_usd =
        parse_optional_positive_f64(args.trial_max_cost_usd, "trial_max_cost_usd")?;

    let name = if args.name.is_none() {
        None
    } else if let Some(s) = args.name.unpack_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            bail!("eval_suite `name` must not be empty");
        }
        Some(trimmed.to_owned())
    } else {
        bail!(
            "eval_suite `name` must be a string or None, got `{}`",
            args.name.get_type()
        );
    };

    let dataset = parse_dataset(args.dataset)?;
    let mut callbacks: Vec<Value<'v>> = Vec::new();
    let graders = parse_graders(args.graders, ir, &mut callbacks)?;

    let spec = EvalSuiteSpecData {
        name,
        dataset,
        trials: args.trials as u32,
        concurrency: args.concurrency as usize,
        max_cost_usd,
        trial_max_cost_usd,
        max_transitions: args.max_transitions as usize,
        graders,
    };

    Ok(StarlarkEvalSuite {
        machine: args.machine,
        spec: EvalSuiteDataHolder(spec),
        callbacks,
    })
}

fn parse_optional_positive_f64(val: Value<'_>, field: &str) -> anyhow::Result<Option<f64>> {
    if val.is_none() {
        return Ok(None);
    }
    let num = extract_f64(val)
        .ok_or_else(|| anyhow::anyhow!("eval_suite `{field}` must be a positive number or None"))?;
    if !num.is_finite() || num <= 0.0 {
        bail!("eval_suite `{field}` must be > 0, got {num}");
    }
    Ok(Some(num))
}

fn extract_f64(val: Value<'_>) -> Option<f64> {
    if let Some(i) = val.unpack_i32() {
        return Some(f64::from(i));
    }
    let json = val.to_json_value().ok()?;
    json.as_f64()
}

fn parse_dataset<'v>(val: Value<'v>) -> anyhow::Result<EvalDatasetSpec> {
    if let Some(list) = ListRef::from_value(val) {
        let mut cases = Vec::with_capacity(list.len());
        let mut seen = HashSet::new();
        for (idx, item) in list.iter().enumerate() {
            let case = parse_eval_case(item)
                .with_context(|| format!("invalid eval_case at dataset[{idx}]"))?;
            if !seen.insert(case.name.clone()) {
                bail!("duplicate eval_case name `{}` in dataset", case.name);
            }
            cases.push(case);
        }
        return Ok(EvalDatasetSpec::Inline(cases));
    }

    if let Some(dict) = DictRef::from_value(val) {
        let kind = get_dict_str(&dict, "__kind")?
            .ok_or_else(|| anyhow::anyhow!("dataset dict must be created by jsonl_dataset(...) or harbor_dataset(...)"))?;
        match kind.as_str() {
            "jsonl_dataset" => {
                let path = get_dict_str(&dict, "path")?
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("jsonl_dataset `path` must be a non-empty string"))?;
                let instruction_key = get_dict_str(&dict, "instruction_key")?;
                return Ok(EvalDatasetSpec::Jsonl {
                    path,
                    instruction_key,
                });
            }
            "harbor_dataset" => {
                let path = get_dict_str(&dict, "path")?
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("harbor_dataset `path` must be a non-empty string"))?;
                let context_key = get_dict_str(&dict, "context_key")?
                    .unwrap_or_else(|| "instruction".to_owned());
                let event = get_dict_str(&dict, "event")?;
                let event_field = get_dict_str(&dict, "event_field")?
                    .unwrap_or_else(|| "text".to_owned());
                return Ok(EvalDatasetSpec::Harbor {
                    path,
                    context_key,
                    event,
                    event_field,
                });
            }
            other => bail!("unknown dataset kind `{other}`"),
        }
    }

    bail!(
        "eval_suite `dataset` must be a list of eval_case(...) dicts, jsonl_dataset(...), or harbor_dataset(...), got `{}`",
        val.get_type()
    )
}

fn parse_eval_case<'v>(val: Value<'v>) -> anyhow::Result<EvalCaseSpec> {
    let dict = DictRef::from_value(val)
        .ok_or_else(|| anyhow::anyhow!("eval_case must be a dict, got `{}`", val.get_type()))?;
    let name = get_dict_str(&dict, "name")?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("eval_case `name` must be a non-empty string"))?;

    let context = match get_dict_val(&dict, "context") {
        None => JsonValue::Object(serde_json::Map::new()),
        Some(v) if v.is_none() => JsonValue::Object(serde_json::Map::new()),
        Some(v) => {
            if DictRef::from_value(v).is_none() && Record::from_value(v).is_none() {
                bail!(
                    "eval_case `{name}` `context` must be a dict or record, got `{}`",
                    v.get_type()
                );
            }
            v.to_json_value()
                .map_err(|e| anyhow::anyhow!("failed to serialize eval_case `{name}` context: {e}"))?
        }
    };

    let mut events = Vec::new();
    if let Some(ev_list_val) = get_dict_val(&dict, "events")
        && !ev_list_val.is_none()
    {
        let ev_list = ListRef::from_value(ev_list_val).ok_or_else(|| {
            anyhow::anyhow!("eval_case `{name}` `events` must be a list of send_event(...) dicts")
        })?;
        for (idx, step_val) in ev_list.iter().enumerate() {
            let step_dict = DictRef::from_value(step_val).ok_or_else(|| {
                anyhow::anyhow!("eval_case `{name}` events[{idx}] must be a dict")
            })?;
            let event = get_dict_str(&step_dict, "event")?
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("eval_case `{name}` events[{idx}] `event` must be a non-empty string")
                })?;
            let payload = match get_dict_val(&step_dict, "payload") {
                None => JsonValue::Null,
                Some(v) if v.is_none() => JsonValue::Null,
                Some(v) => v.to_json_value().map_err(|e| {
                    anyhow::anyhow!("failed to serialize eval_case `{name}` events[{idx}] payload: {e}")
                })?,
            };
            events.push(EvalEventStep { event, payload });
        }
    }

    let expected = match get_dict_val(&dict, "expected") {
        None => JsonValue::Object(serde_json::Map::new()),
        Some(v) if v.is_none() => JsonValue::Object(serde_json::Map::new()),
        Some(v) => v.to_json_value().map_err(|e| {
            anyhow::anyhow!("failed to serialize eval_case `{name}` expected: {e}")
        })?,
    };

    let mut tags = Vec::new();
    if let Some(tags_val) = get_dict_val(&dict, "tags")
        && !tags_val.is_none()
    {
        let tags_list = ListRef::from_value(tags_val)
            .ok_or_else(|| anyhow::anyhow!("eval_case `{name}` `tags` must be a list[str]"))?;
        for t in tags_list.iter() {
            let s = t
                .unpack_str()
                .ok_or_else(|| anyhow::anyhow!("eval_case `{name}` tag must be a string"))?;
            tags.push(s.to_owned());
        }
    }

    Ok(EvalCaseSpec {
        name,
        context,
        events,
        expected,
        tags,
    })
}

fn parse_graders<'v>(
    val: Value<'v>,
    ir: &MachineDef,
    callbacks: &mut Vec<Value<'v>>,
) -> anyhow::Result<Vec<EvalGraderSpec>> {
    let list = ListRef::from_value(val).ok_or_else(|| {
        anyhow::anyhow!("eval_suite `graders` must be a list, got `{}`", val.get_type())
    })?;

    let mut graders = Vec::with_capacity(list.len());
    let mut seen_names = HashSet::new();

    for (idx, item) in list.iter().enumerate() {
        let dict = DictRef::from_value(item).ok_or_else(|| {
            anyhow::anyhow!("eval_suite graders[{idx}] must be a grader dict, got `{}`", item.get_type())
        })?;
        let kind = get_dict_str(&dict, "__kind")?
            .ok_or_else(|| anyhow::anyhow!("eval_suite graders[{idx}] missing `__kind`; use grade_fn/grade_final_state/grade_decide/grade_llm"))?;
        let name = get_dict_str(&dict, "name")?
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("eval_suite graders[{idx}] `name` must be a non-empty string"))?;
        if !seen_names.insert(name.clone()) {
            bail!("duplicate grader name `{name}` in eval_suite");
        }
        let weight = match get_dict_val(&dict, "weight") {
            None => 1.0,
            Some(v) if v.is_none() => 1.0,
            Some(v) => extract_f64(v).ok_or_else(|| {
                anyhow::anyhow!("grader `{name}` `weight` must be a positive number")
            })?,
        };
        if !weight.is_finite() || weight <= 0.0 {
            bail!("grader `{name}` `weight` must be > 0, got {weight}");
        }

        let spec = match kind.as_str() {
            "grade_fn" => {
                let cb = get_dict_val(&dict, "fn")
                    .ok_or_else(|| anyhow::anyhow!("grade_fn `{name}` missing `fn` callable"))?;
                if cb.is_none() {
                    bail!("grade_fn `{name}` `fn` must be a callable function");
                }
                let callback_idx = callbacks.len();
                callbacks.push(cb);
                EvalGraderSpec::Fn {
                    name,
                    callback_idx,
                    weight,
                }
            }
            "grade_final_state" => {
                let target = match get_dict_val(&dict, "target") {
                    None => None,
                    Some(v) if v.is_none() => None,
                    Some(v) => {
                        let sid = if let Some(s) = v.downcast_ref::<StarlarkStateId>() {
                            s.0.clone()
                        } else if let Some(s) = v.unpack_str() {
                            StateId::new(s)
                        } else {
                            bail!(
                                "grade_final_state `{name}` `target` must be a StateId or string, got `{}`",
                                v.get_type()
                            );
                        };
                        if !state_exists_in_machine(ir, &sid) {
                            bail!(
                                "grade_final_state `{name}` references unknown state `{sid}` in machine `{}`",
                                ir.id
                            );
                        }
                        Some(sid)
                    }
                };
                EvalGraderSpec::FinalState {
                    name,
                    target,
                    weight,
                }
            }
            "grade_decide" => {
                let question = get_dict_str(&dict, "question")?
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("grade_decide `{name}` `question` must be non-empty"))?;
                let provider = match get_dict_val(&dict, "provider") {
                    None => JsonValue::Null,
                    Some(v) if v.is_none() => JsonValue::Null,
                    Some(v) => v.to_json_value().map_err(|e| {
                        anyhow::anyhow!("grade_decide `{name}` invalid provider: {e}")
                    })?,
                };
                let evidence_callback_idx = match get_dict_val(&dict, "evidence") {
                    None => None,
                    Some(v) if v.is_none() => None,
                    Some(v) => {
                        let idx = callbacks.len();
                        callbacks.push(v);
                        Some(idx)
                    }
                };
                let threshold = match get_dict_val(&dict, "threshold") {
                    None => 0.5,
                    Some(v) if v.is_none() => 0.5,
                    Some(v) => extract_f64(v).ok_or_else(|| {
                        anyhow::anyhow!("grade_decide `{name}` `threshold` must be a number in 0..=1")
                    })?,
                };
                if !(0.0..=1.0).contains(&threshold) {
                    bail!("grade_decide `{name}` `threshold` must be between 0.0 and 1.0, got {threshold}");
                }
                EvalGraderSpec::Decide {
                    name,
                    question,
                    provider,
                    evidence_callback_idx,
                    threshold,
                    weight,
                }
            }
            "grade_llm" => {
                let model = get_dict_str(&dict, "model")?
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("grade_llm `{name}` `model` must be a non-empty string"))?;
                let system = get_dict_str(&dict, "system")?;
                let prompt_val = get_dict_val(&dict, "prompt")
                    .ok_or_else(|| anyhow::anyhow!("grade_llm `{name}` requires `prompt` (string or callable)"))?;
                let (prompt_callback_idx, prompt_template) = if let Some(s) = prompt_val.unpack_str() {
                    if s.trim().is_empty() {
                        bail!("grade_llm `{name}` `prompt` string must not be empty");
                    }
                    (None, Some(s.to_owned()))
                } else if !prompt_val.is_none() {
                    let idx = callbacks.len();
                    callbacks.push(prompt_val);
                    (Some(idx), None)
                } else {
                    bail!("grade_llm `{name}` `prompt` must be a string or callable");
                };
                EvalGraderSpec::Llm {
                    name,
                    model,
                    system,
                    prompt_callback_idx,
                    prompt_template,
                    weight,
                }
            }
            other => bail!("unknown grader kind `{other}` in grader `{name}`"),
        };

        graders.push(spec);
    }

    Ok(graders)
}

fn state_exists_in_machine(ir: &MachineDef, target: &StateId) -> bool {
    fn search(
        nodes: &indexmap::IndexMap<StateId, starness_ir::StateNodeDef>,
        target: &StateId,
    ) -> bool {
        if nodes.contains_key(target) {
            return true;
        }
        nodes.values().any(|n| match &n.kind {
            starness_ir::StateKind::Compound { states, .. }
            | starness_ir::StateKind::Parallel { states } => search(states, target),
            _ => false,
        })
    }
    search(&ir.states, target)
}

fn get_dict_val<'v>(dict: &DictRef<'v>, key: &str) -> Option<Value<'v>> {
    dict.iter()
        .find(|(k, _)| k.unpack_str() == Some(key))
        .map(|(_, v)| v)
}

fn get_dict_str(dict: &DictRef<'_>, key: &str) -> anyhow::Result<Option<String>> {
    let Some(v) = get_dict_val(dict, key) else {
        return Ok(None);
    };
    if v.is_none() {
        return Ok(None);
    }
    let s = v
        .unpack_str()
        .ok_or_else(|| anyhow::anyhow!("field `{key}` must be a string, got `{}`", v.get_type()))?;
    Ok(Some(s.to_owned()))
}
