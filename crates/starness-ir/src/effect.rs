use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value as JsonValue;

use crate::BudgetDef;

/// Typed index into a compiled chart's unified callable table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CallableId(pub usize);

impl fmt::Display for CallableId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Typed index into a compiled chart's MCP agent tool table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolId(pub usize);

impl fmt::Display for ToolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Typed index into a compiled chart's child statechart table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChildChartId(pub usize);

impl fmt::Display for ChildChartId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Built-in runtime effect services provided by `@starness/*` modules and the prelude.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BuiltinService {
    Http,
    Exec,
    Acp,
    Mcp,
    Decide,
    Llm,
    Batch,
    Statechart,
    Clock,
}

impl BuiltinService {
    pub const ALL: [Self; 9] = [
        Self::Http,
        Self::Exec,
        Self::Acp,
        Self::Mcp,
        Self::Decide,
        Self::Llm,
        Self::Batch,
        Self::Statechart,
        Self::Clock,
    ];

    pub const fn service_name(self) -> &'static str {
        match self {
            Self::Http => "__starness_builtin_http__",
            Self::Exec => "__starness_builtin_exec__",
            Self::Acp => "__starness_builtin_acp__",
            Self::Mcp => "__starness_builtin_mcp__",
            Self::Decide => "__starness_builtin_decide__",
            Self::Llm => "__starness_builtin_llm__",
            Self::Batch => "__starness_builtin_batch__",
            Self::Statechart => "__starness_builtin_statechart__",
            Self::Clock => "__starness_builtin_clock__",
        }
    }

    pub const fn display_kind(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Exec => "exec",
            Self::Acp => "acp",
            Self::Mcp => "mcp",
            Self::Decide => "decide",
            Self::Llm => "llm",
            Self::Batch => "batch",
            Self::Statechart => "statechart",
            Self::Clock => "clock",
        }
    }

    pub const fn module_name(self) -> &'static str {
        match self {
            Self::Http => "@starness/http",
            Self::Exec => "@starness/exec",
            Self::Acp => "@starness/acp",
            Self::Mcp => "@starness/mcp",
            Self::Decide => "@starness/decide",
            Self::Llm => "@starness/llm",
            Self::Batch => "@starness/batch",
            Self::Statechart => "@starness/statechart",
            Self::Clock => "@starness/clock",
        }
    }

    pub fn from_service_name(name: &str) -> Option<Self> {
        match name {
            "__starness_builtin_http__" => Some(Self::Http),
            "__starness_builtin_exec__" => Some(Self::Exec),
            "__starness_builtin_acp__" => Some(Self::Acp),
            "__starness_builtin_mcp__" => Some(Self::Mcp),
            "__starness_builtin_decide__" => Some(Self::Decide),
            "__starness_builtin_llm__" => Some(Self::Llm),
            "__starness_builtin_batch__" => Some(Self::Batch),
            "__starness_builtin_statechart__" => Some(Self::Statechart),
            "__starness_builtin_clock__" => Some(Self::Clock),
            _ => None,
        }
    }
}

impl fmt::Display for BuiltinService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.service_name())
    }
}

/// Typed identifier for an invoked service: either a built-in `@starness/*` driver or a custom host service.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ServiceRef {
    Builtin(BuiltinService),
    Custom(String),
}

impl ServiceRef {
    pub fn parse(raw: &str) -> Self {
        match BuiltinService::from_service_name(raw) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(raw.to_owned()),
        }
    }

    pub fn as_service_name(&self) -> &str {
        match self {
            Self::Builtin(builtin) => builtin.service_name(),
            Self::Custom(name) => name.as_str(),
        }
    }

    pub const fn builtin(&self) -> Option<BuiltinService> {
        match self {
            Self::Builtin(builtin) => Some(*builtin),
            Self::Custom(_) => None,
        }
    }

    pub fn display_label(&self) -> &str {
        match self {
            Self::Builtin(builtin) => builtin.display_kind(),
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl From<&str> for ServiceRef {
    fn from(value: &str) -> Self {
        Self::parse(value)
    }
}

impl From<String> for ServiceRef {
    fn from(value: String) -> Self {
        match BuiltinService::from_service_name(&value) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(value),
        }
    }
}

impl fmt::Display for ServiceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_service_name())
    }
}

impl Serialize for ServiceRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_service_name())
    }
}

impl<'de> Deserialize<'de> for ServiceRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from(raw))
    }
}

/// Typed representation of a lowered invocation argument expression with no JSON sentinel keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ValueExpr {
    Literal(JsonValue),
    Callable(CallableId),
    ToolRef(ToolId),
    ChildChartRef(ChildChartId),
    Object(IndexMap<String, ValueExpr>),
    List(Vec<ValueExpr>),
}

impl Default for ValueExpr {
    fn default() -> Self {
        Self::Literal(JsonValue::Null)
    }
}

impl ValueExpr {
    pub fn null() -> Self {
        Self::Literal(JsonValue::Null)
    }

    pub fn as_literal(&self) -> Option<&JsonValue> {
        match self {
            Self::Literal(val) => Some(val),
            _ => None,
        }
    }

    pub fn get_field(&self, key: &str) -> Option<&ValueExpr> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }

    /// Reads a literal JSON field whether this expression is a dynamic `Object` or collapsed `Literal(Object)`.
    pub fn get_literal_field(&self, key: &str) -> Option<&JsonValue> {
        match self {
            Self::Object(map) => map.get(key)?.as_literal(),
            Self::Literal(JsonValue::Object(map)) => map.get(key),
            _ => None,
        }
    }

    pub fn is_static(&self) -> bool {
        match self {
            Self::Literal(_) => true,
            Self::Callable(_) | Self::ToolRef(_) | Self::ChildChartRef(_) => false,
            Self::Object(map) => map.values().all(Self::is_static),
            Self::List(items) => items.iter().all(Self::is_static),
        }
    }

    pub fn from_object_if_dynamic(entries: IndexMap<String, ValueExpr>) -> Self {
        if entries.values().all(|v| matches!(v, Self::Literal(_))) {
            let mut map = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                if let Self::Literal(val) = v {
                    map.insert(k, val);
                }
            }
            Self::Literal(JsonValue::Object(map))
        } else {
            Self::Object(entries)
        }
    }

    pub fn from_list_if_dynamic(items: Vec<ValueExpr>) -> Self {
        if items.iter().all(|v| matches!(v, Self::Literal(_))) {
            let arr = items
                .into_iter()
                .filter_map(|v| match v {
                    Self::Literal(val) => Some(val),
                    _ => None,
                })
                .collect();
            Self::Literal(JsonValue::Array(arr))
        } else {
            Self::List(items)
        }
    }

    pub fn walk_literals(&self, f: &mut impl FnMut(&JsonValue)) {
        match self {
            Self::Literal(val) => f(val),
            Self::Object(map) => {
                for v in map.values() {
                    v.walk_literals(f);
                }
            }
            Self::List(items) => {
                for item in items {
                    item.walk_literals(f);
                }
            }
            Self::Callable(_) | Self::ToolRef(_) | Self::ChildChartRef(_) => {}
        }
    }

    pub fn walk_callables(&self, f: &mut impl FnMut(CallableId)) {
        match self {
            Self::Callable(id) => f(*id),
            Self::Object(map) => {
                for v in map.values() {
                    v.walk_callables(f);
                }
            }
            Self::List(items) => {
                for item in items {
                    item.walk_callables(f);
                }
            }
            Self::Literal(_) | Self::ToolRef(_) | Self::ChildChartRef(_) => {}
        }
    }

    pub fn walk_tools(&self, f: &mut impl FnMut(ToolId)) {
        match self {
            Self::ToolRef(id) => f(*id),
            Self::Object(map) => {
                for v in map.values() {
                    v.walk_tools(f);
                }
            }
            Self::List(items) => {
                for item in items {
                    item.walk_tools(f);
                }
            }
            Self::Literal(_) | Self::Callable(_) | Self::ChildChartRef(_) => {}
        }
    }

    pub fn walk_child_charts(&self, f: &mut impl FnMut(ChildChartId)) {
        match self {
            Self::ChildChartRef(id) => f(*id),
            Self::Object(map) => {
                for v in map.values() {
                    v.walk_child_charts(f);
                }
            }
            Self::List(items) => {
                for item in items {
                    item.walk_child_charts(f);
                }
            }
            Self::Literal(_) | Self::Callable(_) | Self::ToolRef(_) => {}
        }
    }

    fn take_field(map: &mut IndexMap<String, ValueExpr>, key: &str) -> Option<ValueExpr> {
        map.shift_remove(key)
    }

    fn into_object_map(self) -> Result<IndexMap<String, ValueExpr>, Self> {
        match self {
            Self::Object(map) => Ok(map),
            Self::Literal(JsonValue::Object(map)) => Ok(map
                .into_iter()
                .map(|(k, v)| (k, Self::Literal(v)))
                .collect()),
            other => Err(other),
        }
    }
}

/// Typed representation of every built-in and custom effect invocation in the IR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum EffectSpec {
    Http {
        request: ValueExpr,
    },
    Exec {
        spec: ValueExpr,
    },
    Acp {
        agent: ValueExpr,
        prompt: ValueExpr,
        context: ValueExpr,
        tools: Vec<ToolId>,
    },
    Mcp {
        server: ValueExpr,
        tool: ValueExpr,
        arguments: ValueExpr,
        check_tool_error: bool,
    },
    Decide {
        provider: ValueExpr,
        evidence: ValueExpr,
        questions: ValueExpr,
        images: ValueExpr,
        timeout_ms: Option<u64>,
    },
    Llm {
        model: ValueExpr,
        prompt: ValueExpr,
        messages: ValueExpr,
        system: ValueExpr,
        system_cache: ValueExpr,
        context: ValueExpr,
        tools: ValueExpr,
        tool_choice: ValueExpr,
        schema: ValueExpr,
        stream: bool,
        timeout_ms: Option<u64>,
    },
    Batch {
        items: ValueExpr,
        max_concurrency: usize,
    },
    Statechart {
        chart: ChildChartId,
        chart_id: String,
        input: ValueExpr,
        budget: Option<BudgetDef>,
        max_depth: Option<usize>,
    },
    Clock {
        input: ValueExpr,
    },
    Custom {
        service: String,
        input: ValueExpr,
    },
}

const STATECHART_REF_KEY: &str = "__starness_statechart_ref__";

impl EffectSpec {
    pub fn service_ref(&self) -> ServiceRef {
        match self {
            Self::Http { .. } => ServiceRef::Builtin(BuiltinService::Http),
            Self::Exec { .. } => ServiceRef::Builtin(BuiltinService::Exec),
            Self::Acp { .. } => ServiceRef::Builtin(BuiltinService::Acp),
            Self::Mcp { .. } => ServiceRef::Builtin(BuiltinService::Mcp),
            Self::Decide { .. } => ServiceRef::Builtin(BuiltinService::Decide),
            Self::Llm { .. } => ServiceRef::Builtin(BuiltinService::Llm),
            Self::Batch { .. } => ServiceRef::Builtin(BuiltinService::Batch),
            Self::Statechart { .. } => ServiceRef::Builtin(BuiltinService::Statechart),
            Self::Clock { .. } => ServiceRef::Builtin(BuiltinService::Clock),
            Self::Custom { service, .. } => ServiceRef::parse(service),
        }
    }

    pub fn builtin_service(&self) -> Option<BuiltinService> {
        self.service_ref().builtin()
    }

    /// Parses a lowered service reference and `ValueExpr` into the corresponding typed variant.
    /// Falls back to `Custom` if a built-in service name was invoked directly with an untyped shape.
    pub fn from_service_and_expr(service: ServiceRef, expr: ValueExpr) -> Self {
        let Some(builtin) = service.builtin() else {
            return Self::Custom {
                service: service.as_service_name().to_owned(),
                input: expr,
            };
        };
        let fallback = |raw: ValueExpr| Self::Custom {
            service: builtin.service_name().to_owned(),
            input: raw,
        };
        match builtin {
            BuiltinService::Http => Self::Http { request: expr },
            BuiltinService::Exec => Self::Exec { spec: expr },
            BuiltinService::Acp => {
                let mut map = match expr.into_object_map() {
                    Ok(m) => m,
                    Err(raw) => return fallback(raw),
                };
                let Some(tools_expr) = ValueExpr::take_field(&mut map, "tools")
                    .or_else(|| Some(ValueExpr::Literal(JsonValue::Array(Vec::new()))))
                else {
                    return fallback(ValueExpr::from_object_if_dynamic(map));
                };
                let tools = match extract_tool_ids(&tools_expr) {
                    Some(ids) => ids,
                    None => {
                        map.insert("tools".to_owned(), tools_expr);
                        return fallback(ValueExpr::from_object_if_dynamic(map));
                    }
                };
                let agent = ValueExpr::take_field(&mut map, "agent").unwrap_or_default();
                let prompt = ValueExpr::take_field(&mut map, "prompt").unwrap_or_default();
                let context = ValueExpr::take_field(&mut map, "context").unwrap_or_default();
                Self::Acp {
                    agent,
                    prompt,
                    context,
                    tools,
                }
            }
            BuiltinService::Mcp => {
                let mut map = match expr.into_object_map() {
                    Ok(m) => m,
                    Err(raw) => return fallback(raw),
                };
                let server = ValueExpr::take_field(&mut map, "server").unwrap_or_default();
                let tool = ValueExpr::take_field(&mut map, "tool").unwrap_or_default();
                let arguments = ValueExpr::take_field(&mut map, "arguments").unwrap_or_else(|| {
                    ValueExpr::Literal(JsonValue::Object(serde_json::Map::new()))
                });
                let check_tool_error = ValueExpr::take_field(&mut map, "check_tool_error")
                    .and_then(|v| v.as_literal().and_then(JsonValue::as_bool))
                    .unwrap_or(true);
                Self::Mcp {
                    server,
                    tool,
                    arguments,
                    check_tool_error,
                }
            }
            BuiltinService::Decide => {
                let mut map = match expr.into_object_map() {
                    Ok(m) => m,
                    Err(raw) => return fallback(raw),
                };
                let provider = ValueExpr::take_field(&mut map, "provider").unwrap_or_default();
                let evidence = ValueExpr::take_field(&mut map, "evidence").unwrap_or_default();
                let questions = ValueExpr::take_field(&mut map, "questions").unwrap_or_default();
                let images = ValueExpr::take_field(&mut map, "images").unwrap_or_default();
                let timeout_ms = ValueExpr::take_field(&mut map, "timeout_ms")
                    .and_then(|v| v.as_literal().and_then(JsonValue::as_u64));
                Self::Decide {
                    provider,
                    evidence,
                    questions,
                    images,
                    timeout_ms,
                }
            }
            BuiltinService::Llm => {
                let mut map = match expr.into_object_map() {
                    Ok(m) => m,
                    Err(raw) => return fallback(raw),
                };
                let model = ValueExpr::take_field(&mut map, "model").unwrap_or_default();
                let prompt = ValueExpr::take_field(&mut map, "prompt").unwrap_or_default();
                let messages = ValueExpr::take_field(&mut map, "messages").unwrap_or_default();
                let system = ValueExpr::take_field(&mut map, "system").unwrap_or_default();
                let system_cache =
                    ValueExpr::take_field(&mut map, "system_cache").unwrap_or_default();
                let context = ValueExpr::take_field(&mut map, "context").unwrap_or_default();
                let tools = ValueExpr::take_field(&mut map, "tools").unwrap_or_else(|| {
                    ValueExpr::Literal(JsonValue::Array(Vec::new()))
                });
                let tool_choice =
                    ValueExpr::take_field(&mut map, "tool_choice").unwrap_or_default();
                let schema = ValueExpr::take_field(&mut map, "schema").unwrap_or_default();
                let stream = ValueExpr::take_field(&mut map, "stream")
                    .and_then(|v| v.as_literal().and_then(JsonValue::as_bool))
                    .unwrap_or(true);
                let timeout_ms = ValueExpr::take_field(&mut map, "timeout_ms")
                    .and_then(|v| v.as_literal().and_then(JsonValue::as_u64));
                Self::Llm {
                    model,
                    prompt,
                    messages,
                    system,
                    system_cache,
                    context,
                    tools,
                    tool_choice,
                    schema,
                    stream,
                    timeout_ms,
                }
            }
            BuiltinService::Batch => {
                let mut map = match expr.into_object_map() {
                    Ok(m) => m,
                    Err(raw) => return fallback(raw),
                };
                let items = ValueExpr::take_field(&mut map, "items").unwrap_or_else(|| {
                    ValueExpr::Literal(JsonValue::Array(Vec::new()))
                });
                let max_concurrency = ValueExpr::take_field(&mut map, "max_concurrency")
                    .and_then(|v| v.as_literal().and_then(JsonValue::as_u64))
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(4);
                Self::Batch {
                    items,
                    max_concurrency,
                }
            }
            BuiltinService::Statechart => {
                let mut map = match expr.into_object_map() {
                    Ok(m) => m,
                    Err(raw) => return fallback(raw),
                };
                let Some(ValueExpr::ChildChartRef(chart)) = map.get("chart") else {
                    return fallback(ValueExpr::from_object_if_dynamic(map));
                };
                let chart = *chart;
                let _ = ValueExpr::take_field(&mut map, "chart");
                let chart_id = ValueExpr::take_field(&mut map, STATECHART_REF_KEY)
                    .and_then(|v| v.as_literal().and_then(JsonValue::as_str).map(str::to_owned))
                    .unwrap_or_default();
                let input = ValueExpr::take_field(&mut map, "input").unwrap_or_default();
                let budget = ValueExpr::take_field(&mut map, "budget")
                    .and_then(|v| v.as_literal().cloned())
                    .and_then(|val| serde_json::from_value::<BudgetDef>(val).ok());
                let max_depth = ValueExpr::take_field(&mut map, "max_depth")
                    .and_then(|v| v.as_literal().and_then(JsonValue::as_u64))
                    .and_then(|n| usize::try_from(n).ok());
                Self::Statechart {
                    chart,
                    chart_id,
                    input,
                    budget,
                    max_depth,
                }
            }
            BuiltinService::Clock => Self::Clock { input: expr },
        }
    }

    /// Reconstructs the `ValueExpr` shape expected by Wave 1 JSON effect drivers until Wave 2
    /// introduces typed `EffectDriver` execution.
    pub fn to_input_expr(&self) -> ValueExpr {
        match self {
            Self::Http { request } => request.clone(),
            Self::Exec { spec } => spec.clone(),
            Self::Acp {
                agent,
                prompt,
                context,
                tools,
            } => {
                let mut map = IndexMap::with_capacity(4);
                map.insert("agent".to_owned(), agent.clone());
                map.insert("prompt".to_owned(), prompt.clone());
                map.insert("context".to_owned(), context.clone());
                map.insert(
                    "tools".to_owned(),
                    ValueExpr::from_list_if_dynamic(
                        tools.iter().copied().map(ValueExpr::ToolRef).collect(),
                    ),
                );
                ValueExpr::from_object_if_dynamic(map)
            }
            Self::Mcp {
                server,
                tool,
                arguments,
                check_tool_error,
            } => {
                let mut map = IndexMap::with_capacity(4);
                map.insert("server".to_owned(), server.clone());
                map.insert("tool".to_owned(), tool.clone());
                map.insert("arguments".to_owned(), arguments.clone());
                map.insert(
                    "check_tool_error".to_owned(),
                    ValueExpr::Literal(JsonValue::Bool(*check_tool_error)),
                );
                ValueExpr::from_object_if_dynamic(map)
            }
            Self::Decide {
                provider,
                evidence,
                questions,
                images,
                timeout_ms,
            } => {
                let mut map = IndexMap::with_capacity(5);
                map.insert("provider".to_owned(), provider.clone());
                map.insert("evidence".to_owned(), evidence.clone());
                map.insert("questions".to_owned(), questions.clone());
                map.insert("images".to_owned(), images.clone());
                if let Some(ms) = timeout_ms {
                    map.insert("timeout_ms".to_owned(), ValueExpr::Literal((*ms).into()));
                }
                ValueExpr::from_object_if_dynamic(map)
            }
            Self::Llm {
                model,
                prompt,
                messages,
                system,
                system_cache,
                context,
                tools,
                tool_choice,
                schema,
                stream,
                timeout_ms,
            } => {
                let mut map = IndexMap::with_capacity(11);
                map.insert("model".to_owned(), model.clone());
                map.insert("prompt".to_owned(), prompt.clone());
                map.insert("messages".to_owned(), messages.clone());
                map.insert("system".to_owned(), system.clone());
                map.insert("system_cache".to_owned(), system_cache.clone());
                map.insert("context".to_owned(), context.clone());
                map.insert("tools".to_owned(), tools.clone());
                map.insert("tool_choice".to_owned(), tool_choice.clone());
                map.insert("schema".to_owned(), schema.clone());
                map.insert("stream".to_owned(), ValueExpr::Literal(JsonValue::Bool(*stream)));
                if let Some(ms) = timeout_ms {
                    map.insert("timeout_ms".to_owned(), ValueExpr::Literal((*ms).into()));
                }
                ValueExpr::from_object_if_dynamic(map)
            }
            Self::Batch {
                items,
                max_concurrency,
            } => {
                let mut map = IndexMap::with_capacity(2);
                map.insert("items".to_owned(), items.clone());
                map.insert(
                    "max_concurrency".to_owned(),
                    ValueExpr::Literal((*max_concurrency as u64).into()),
                );
                ValueExpr::from_object_if_dynamic(map)
            }
            Self::Statechart {
                chart,
                chart_id,
                input,
                budget,
                max_depth,
            } => {
                let mut map = IndexMap::with_capacity(5);
                map.insert("chart".to_owned(), ValueExpr::ChildChartRef(*chart));
                map.insert(
                    STATECHART_REF_KEY.to_owned(),
                    ValueExpr::Literal(JsonValue::String(chart_id.clone())),
                );
                map.insert("input".to_owned(), input.clone());
                if let Some(b) = budget {
                    map.insert(
                        "budget".to_owned(),
                        ValueExpr::Literal(serde_json::to_value(b).unwrap_or(JsonValue::Null)),
                    );
                }
                if let Some(d) = max_depth {
                    map.insert("max_depth".to_owned(), ValueExpr::Literal((*d as u64).into()));
                }
                ValueExpr::from_object_if_dynamic(map)
            }
            Self::Clock { input } => input.clone(),
            Self::Custom { input, .. } => input.clone(),
        }
    }

    pub fn walk_literals(&self, f: &mut impl FnMut(&JsonValue)) {
        match self {
            Self::Http { request } => request.walk_literals(f),
            Self::Exec { spec } => spec.walk_literals(f),
            Self::Acp {
                agent,
                prompt,
                context,
                ..
            } => {
                agent.walk_literals(f);
                prompt.walk_literals(f);
                context.walk_literals(f);
            }
            Self::Mcp {
                server,
                tool,
                arguments,
                ..
            } => {
                server.walk_literals(f);
                tool.walk_literals(f);
                arguments.walk_literals(f);
            }
            Self::Decide {
                provider,
                evidence,
                questions,
                images,
                ..
            } => {
                provider.walk_literals(f);
                evidence.walk_literals(f);
                questions.walk_literals(f);
                images.walk_literals(f);
            }
            Self::Llm {
                model,
                prompt,
                messages,
                system,
                system_cache,
                context,
                tools,
                tool_choice,
                schema,
                ..
            } => {
                model.walk_literals(f);
                prompt.walk_literals(f);
                messages.walk_literals(f);
                system.walk_literals(f);
                system_cache.walk_literals(f);
                context.walk_literals(f);
                tools.walk_literals(f);
                tool_choice.walk_literals(f);
                schema.walk_literals(f);
            }
            Self::Batch { items, .. } => items.walk_literals(f),
            Self::Statechart { input, .. } => input.walk_literals(f),
            Self::Clock { input } => input.walk_literals(f),
            Self::Custom { input, .. } => input.walk_literals(f),
        }
    }

    pub fn walk_callables(&self, f: &mut impl FnMut(CallableId)) {
        match self {
            Self::Http { request } => request.walk_callables(f),
            Self::Exec { spec } => spec.walk_callables(f),
            Self::Acp {
                agent,
                prompt,
                context,
                ..
            } => {
                agent.walk_callables(f);
                prompt.walk_callables(f);
                context.walk_callables(f);
            }
            Self::Mcp {
                server,
                tool,
                arguments,
                ..
            } => {
                server.walk_callables(f);
                tool.walk_callables(f);
                arguments.walk_callables(f);
            }
            Self::Decide {
                provider,
                evidence,
                questions,
                images,
                ..
            } => {
                provider.walk_callables(f);
                evidence.walk_callables(f);
                questions.walk_callables(f);
                images.walk_callables(f);
            }
            Self::Llm {
                model,
                prompt,
                messages,
                system,
                system_cache,
                context,
                tools,
                tool_choice,
                schema,
                ..
            } => {
                model.walk_callables(f);
                prompt.walk_callables(f);
                messages.walk_callables(f);
                system.walk_callables(f);
                system_cache.walk_callables(f);
                context.walk_callables(f);
                tools.walk_callables(f);
                tool_choice.walk_callables(f);
                schema.walk_callables(f);
            }
            Self::Batch { items, .. } => items.walk_callables(f),
            Self::Statechart { input, .. } => input.walk_callables(f),
            Self::Clock { input } => input.walk_callables(f),
            Self::Custom { input, .. } => input.walk_callables(f),
        }
    }

    pub fn walk_tools(&self, f: &mut impl FnMut(ToolId)) {
        match self {
            Self::Acp {
                agent,
                prompt,
                context,
                tools,
            } => {
                agent.walk_tools(f);
                prompt.walk_tools(f);
                context.walk_tools(f);
                for tid in tools {
                    f(*tid);
                }
            }
            Self::Http { request } => request.walk_tools(f),
            Self::Exec { spec } => spec.walk_tools(f),
            Self::Mcp {
                server,
                tool,
                arguments,
                ..
            } => {
                server.walk_tools(f);
                tool.walk_tools(f);
                arguments.walk_tools(f);
            }
            Self::Decide {
                provider,
                evidence,
                questions,
                images,
                ..
            } => {
                provider.walk_tools(f);
                evidence.walk_tools(f);
                questions.walk_tools(f);
                images.walk_tools(f);
            }
            Self::Llm {
                model,
                prompt,
                messages,
                system,
                system_cache,
                context,
                tools,
                tool_choice,
                schema,
                ..
            } => {
                model.walk_tools(f);
                prompt.walk_tools(f);
                messages.walk_tools(f);
                system.walk_tools(f);
                system_cache.walk_tools(f);
                context.walk_tools(f);
                tools.walk_tools(f);
                tool_choice.walk_tools(f);
                schema.walk_tools(f);
            }
            Self::Batch { items, .. } => items.walk_tools(f),
            Self::Statechart { input, .. } => input.walk_tools(f),
            Self::Clock { input } => input.walk_tools(f),
            Self::Custom { input, .. } => input.walk_tools(f),
        }
    }

    pub fn walk_child_charts(&self, f: &mut impl FnMut(ChildChartId)) {
        match self {
            Self::Statechart { chart, input, .. } => {
                f(*chart);
                input.walk_child_charts(f);
            }
            Self::Http { request } => request.walk_child_charts(f),
            Self::Exec { spec } => spec.walk_child_charts(f),
            Self::Acp {
                agent,
                prompt,
                context,
                ..
            } => {
                agent.walk_child_charts(f);
                prompt.walk_child_charts(f);
                context.walk_child_charts(f);
            }
            Self::Mcp {
                server,
                tool,
                arguments,
                ..
            } => {
                server.walk_child_charts(f);
                tool.walk_child_charts(f);
                arguments.walk_child_charts(f);
            }
            Self::Decide {
                provider,
                evidence,
                questions,
                images,
                ..
            } => {
                provider.walk_child_charts(f);
                evidence.walk_child_charts(f);
                questions.walk_child_charts(f);
                images.walk_child_charts(f);
            }
            Self::Llm {
                model,
                prompt,
                messages,
                system,
                system_cache,
                context,
                tools,
                tool_choice,
                schema,
                ..
            } => {
                model.walk_child_charts(f);
                prompt.walk_child_charts(f);
                messages.walk_child_charts(f);
                system.walk_child_charts(f);
                system_cache.walk_child_charts(f);
                context.walk_child_charts(f);
                tools.walk_child_charts(f);
                tool_choice.walk_child_charts(f);
                schema.walk_child_charts(f);
            }
            Self::Batch { items, .. } => items.walk_child_charts(f),
            Self::Clock { input } => input.walk_child_charts(f),
            Self::Custom { input, .. } => input.walk_child_charts(f),
        }
    }
}

fn extract_tool_ids(expr: &ValueExpr) -> Option<Vec<ToolId>> {
    match expr {
        ValueExpr::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    ValueExpr::ToolRef(tid) => out.push(*tid),
                    _ => return None,
                }
            }
            Some(out)
        }
        ValueExpr::Literal(JsonValue::Array(arr)) if arr.is_empty() => Some(Vec::new()),
        _ => None,
    }
}

/// Mutually exclusive payload specification for [`crate::ActionDef::Emit`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EmitPayload {
    Static(JsonValue),
    DynamicSlot(CallableId),
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;
    use crate::{ActionDef, FinalOutput};

    #[test]
    fn typed_ids_serialize_transparently() {
        assert_eq!(serde_json::to_string(&CallableId(7)).unwrap(), "7");
        assert_eq!(serde_json::from_str::<CallableId>("7").unwrap(), CallableId(7));
        assert_eq!(serde_json::to_string(&ToolId(2)).unwrap(), "2");
        assert_eq!(serde_json::from_str::<ToolId>("2").unwrap(), ToolId(2));
        assert_eq!(serde_json::to_string(&ChildChartId(4)).unwrap(), "4");
        assert_eq!(
            serde_json::from_str::<ChildChartId>("4").unwrap(),
            ChildChartId(4)
        );
    }

    #[test]
    fn builtin_service_all_round_trips_and_is_unique() {
        let mut names = HashSet::new();
        let mut kinds = HashSet::new();
        let mut modules = HashSet::new();
        for svc in BuiltinService::ALL {
            assert_eq!(BuiltinService::from_service_name(svc.service_name()), Some(svc));
            assert!(names.insert(svc.service_name()));
            assert!(kinds.insert(svc.display_kind()));
            assert!(modules.insert(svc.module_name()));
        }
        assert_eq!(BuiltinService::from_service_name("FETCH_USER"), None);
    }

    #[test]
    fn service_ref_serializes_transparently_as_string() {
        for svc in BuiltinService::ALL {
            let sr = ServiceRef::Builtin(svc);
            let encoded = serde_json::to_string(&sr).unwrap();
            assert_eq!(encoded, serde_json::to_string(svc.service_name()).unwrap());
            let decoded: ServiceRef = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, sr);
            assert_eq!(decoded.builtin(), Some(svc));
            assert_eq!(decoded.display_label(), svc.display_kind());
            assert_eq!(decoded.to_string(), svc.service_name());
        }

        let custom = ServiceRef::from("FETCH_USER");
        assert_eq!(custom, ServiceRef::Custom("FETCH_USER".to_owned()));
        assert_eq!(custom.builtin(), None);
        assert_eq!(custom.display_label(), "FETCH_USER");
        let encoded = serde_json::to_string(&custom).unwrap();
        assert_eq!(encoded, "\"FETCH_USER\"");
        let decoded: ServiceRef = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, custom);
    }

    #[test]
    fn emit_payload_and_final_output_use_typed_callable_ids() {
        let static_emit = ActionDef::Emit {
            event: "PROGRESS".to_owned(),
            payload: EmitPayload::Static(json!({"pct": 50})),
        };
        let dynamic_emit = ActionDef::Emit {
            event: "PROGRESS".to_owned(),
            payload: EmitPayload::DynamicSlot(CallableId(3)),
        };
        assert_eq!(
            serde_json::from_value::<ActionDef>(serde_json::to_value(&static_emit).unwrap()).unwrap(),
            static_emit
        );
        assert_eq!(
            serde_json::from_value::<ActionDef>(serde_json::to_value(&dynamic_emit).unwrap()).unwrap(),
            dynamic_emit
        );
        assert_eq!(ActionDef::emit_slot_name(CallableId(3)), "__starlark_emit_3");

        let final_out = FinalOutput::DynamicSlot(CallableId(2));
        assert_eq!(
            serde_json::from_value::<FinalOutput>(serde_json::to_value(&final_out).unwrap()).unwrap(),
            final_out
        );
        assert_eq!(FinalOutput::slot_name(CallableId(2)), "__starlark_output_2");
    }

    #[test]
    fn value_expr_collapses_literals_and_walks_refs() {
        let static_obj = ValueExpr::from_object_if_dynamic(IndexMap::from([
            ("a".to_owned(), ValueExpr::Literal(json!(1))),
            ("b".to_owned(), ValueExpr::Literal(json!("x"))),
        ]));
        assert_eq!(static_obj, ValueExpr::Literal(json!({"a": 1, "b": "x"})));
        assert!(static_obj.is_static());
        assert_eq!(static_obj.get_literal_field("b"), Some(&json!("x")));

        let static_list = ValueExpr::from_list_if_dynamic(vec![
            ValueExpr::Literal(json!("one")),
            ValueExpr::Literal(json!("two")),
        ]);
        assert_eq!(static_list, ValueExpr::Literal(json!(["one", "two"])));

        let dynamic_obj = ValueExpr::from_object_if_dynamic(IndexMap::from([
            ("prompt".to_owned(), ValueExpr::Callable(CallableId(1))),
            (
                "tools".to_owned(),
                ValueExpr::from_list_if_dynamic(vec![ValueExpr::ToolRef(ToolId(3))]),
            ),
            ("child".to_owned(), ValueExpr::ChildChartRef(ChildChartId(5))),
            ("meta".to_owned(), ValueExpr::Literal(json!({"k": "v"}))),
        ]));
        assert!(!dynamic_obj.is_static());
        assert!(dynamic_obj.as_literal().is_none());
        assert_eq!(
            dynamic_obj.get_field("child"),
            Some(&ValueExpr::ChildChartRef(ChildChartId(5)))
        );
        assert_eq!(dynamic_obj.get_literal_field("meta"), Some(&json!({"k": "v"})));

        let mut literals = Vec::new();
        let mut callables = Vec::new();
        let mut tools = Vec::new();
        let mut charts = Vec::new();
        dynamic_obj.walk_literals(&mut |v| literals.push(v.clone()));
        dynamic_obj.walk_callables(&mut |id| callables.push(id));
        dynamic_obj.walk_tools(&mut |id| tools.push(id));
        dynamic_obj.walk_child_charts(&mut |id| charts.push(id));
        assert_eq!(literals, vec![json!({"k": "v"})]);
        assert_eq!(callables, vec![CallableId(1)]);
        assert_eq!(tools, vec![ToolId(3)]);
        assert_eq!(charts, vec![ChildChartId(5)]);
    }

    #[test]
    fn effect_spec_round_trips_and_falls_back_cleanly() {
        let acp_expr = ValueExpr::from_object_if_dynamic(IndexMap::from([
            ("agent".to_owned(), ValueExpr::Literal(json!({"id": "coder"}))),
            ("prompt".to_owned(), ValueExpr::Callable(CallableId(0))),
            ("context".to_owned(), ValueExpr::Literal(JsonValue::Null)),
            (
                "tools".to_owned(),
                ValueExpr::from_list_if_dynamic(vec![ValueExpr::ToolRef(ToolId(1))]),
            ),
        ]));
        let acp = EffectSpec::from_service_and_expr(
            ServiceRef::Builtin(BuiltinService::Acp),
            acp_expr,
        );
        assert_eq!(acp.builtin_service(), Some(BuiltinService::Acp));
        assert!(matches!(
            acp,
            EffectSpec::Acp { ref tools, .. } if tools == &[ToolId(1)]
        ));
        let acp_roundtrip =
            EffectSpec::from_service_and_expr(acp.service_ref(), acp.to_input_expr());
        assert_eq!(acp_roundtrip, acp);
        assert_eq!(
            serde_json::from_value::<EffectSpec>(serde_json::to_value(&acp).unwrap()).unwrap(),
            acp
        );

        let sc_expr = ValueExpr::from_object_if_dynamic(IndexMap::from([
            ("chart".to_owned(), ValueExpr::ChildChartRef(ChildChartId(2))),
            (
                STATECHART_REF_KEY.to_owned(),
                ValueExpr::Literal(json!("child_flow")),
            ),
            ("input".to_owned(), ValueExpr::Callable(CallableId(4))),
            ("max_depth".to_owned(), ValueExpr::Literal(json!(3))),
        ]));
        let sc = EffectSpec::from_service_and_expr(
            ServiceRef::Builtin(BuiltinService::Statechart),
            sc_expr,
        );
        assert!(matches!(
            sc,
            EffectSpec::Statechart {
                chart: ChildChartId(2),
                ref chart_id,
                max_depth: Some(3),
                ..
            } if chart_id == "child_flow"
        ));
        let mut sc_charts = Vec::new();
        let mut sc_callables = Vec::new();
        sc.walk_child_charts(&mut |id| sc_charts.push(id));
        sc.walk_callables(&mut |id| sc_callables.push(id));
        assert_eq!(sc_charts, vec![ChildChartId(2)]);
        assert_eq!(sc_callables, vec![CallableId(4)]);

        // Raw untyped builtin call falls back to Custom while preserving ServiceRef.
        let raw_llm = EffectSpec::from_service_and_expr(
            ServiceRef::Builtin(BuiltinService::Llm),
            ValueExpr::Literal(json!("raw")),
        );
        assert_eq!(raw_llm.builtin_service(), Some(BuiltinService::Llm));
        assert!(matches!(raw_llm, EffectSpec::Custom { .. }));
    }
}
