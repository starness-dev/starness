//! Static AST + IR inspection for compiled `.star` statecharts.
//!
//! Extracts capabilities (`llm`, `acp`, `mcp`, `http`, `exec`, `decide`, `batch`, custom),
//! required/optional `@starness/secrets`, `Ctx` JSON Schema + defaults, external events,
//! state counts, and human-in-the-loop indicators without executing any I/O.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use starlark::syntax::AstModule;
use starlark_syntax::syntax::ast::{
    ArgumentP, AstExpr, AstLiteral, AstStmt, ExprP, LoadP, StmtP,
};
use starness_ir::{SECRET_MARKER_KEY, StateId, StateKind, StateNodeDef};

use crate::loader::CompiledChart;
use crate::schema::parse_type_expr;
use crate::stdlib::{
    BUILTIN_ACP_SERVICE, BUILTIN_BATCH_SERVICE, BUILTIN_DECIDE_SERVICE, BUILTIN_EXEC_SERVICE,
    BUILTIN_HTTP_SERVICE, BUILTIN_LLM_SERVICE, BUILTIN_MCP_SERVICE,
};

/// Default OS keychain service namespace (matches `@starness/secrets` default).
pub const DEFAULT_SECRET_KEYCHAIN_SERVICE: &str = "starness";

/// A statically discovered `@starness/secrets` requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRequirement {
    pub name: String,
    pub source: String,
    pub service: String,
    pub optional: bool,
}

/// Static AST metadata gathered across the root `.star` module and its local `load(...)` graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AstScan {
    /// `@starness/*` virtual modules imported by user code.
    pub modules: BTreeSet<String>,
    /// Statically named `secret(...)` call sites found in the AST (including inside `def`/`lambda`).
    pub secrets: Vec<SecretRequirement>,
    /// True if any `secret(...)` call used a non-literal `name` expression.
    pub has_dynamic_secrets: bool,
    /// Best-effort static capability details extracted from DSL calls in the AST,
    /// keyed by capability kind (`"exec"`, `"llm"`, `"acp"`, `"mcp"`, `"http"`, `"decide"`).
    pub capability_details: BTreeMap<String, BTreeSet<String>>,
}

impl AstScan {
    /// Merges another module's AST scan into `self`.
    pub fn merge(&mut self, other: &AstScan) {
        self.modules.extend(other.modules.iter().cloned());
        self.secrets.extend(other.secrets.iter().cloned());
        self.has_dynamic_secrets |= other.has_dynamic_secrets;
        for (kind, items) in &other.capability_details {
            self.capability_details
                .entry(kind.clone())
                .or_default()
                .extend(items.iter().cloned());
        }
    }
}

/// A service capability invoked by a statechart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityInfo {
    /// Normalized capability kind: `llm`, `acp`, `mcp`, `http`, `exec`, `decide`, `batch`, or `custom`.
    pub kind: String,
    /// Underlying runtime service identifier (e.g. `__starness_builtin_llm__` or custom name).
    pub service: String,
    /// Sorted state IDs that invoke this service.
    pub states: Vec<String>,
    /// Best-effort static details (e.g. exec binaries, LLM models, ACP agents, MCP servers, HTTP hosts).
    pub details: Vec<String>,
}

/// Summary counts and identifiers for states in a statechart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateStats {
    pub total: usize,
    pub atomic: usize,
    pub compound: usize,
    pub parallel: usize,
    pub final_states: usize,
    pub history: usize,
    pub ids: Vec<String>,
    pub final_ids: Vec<String>,
}

/// Complete static inspection report for a compiled `.star` statechart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChartInspection {
    pub id: String,
    pub initial: String,
    pub modules: Vec<String>,
    pub capabilities: Vec<CapabilityInfo>,
    pub secrets: Vec<SecretRequirement>,
    pub has_dynamic_secrets: bool,
    pub context_schema: Option<JsonValue>,
    pub context_defaults: JsonValue,
    pub events: Vec<String>,
    pub states: StateStats,
    pub has_human_in_the_loop: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mermaid: Option<String>,
}

/// Scans a single parsed user `.star` `AstModule` for imports, `secret(...)` calls, and
/// best-effort capability details. Built-in `@starness/*` modules should be skipped by callers.
pub fn scan_ast_module(ast: &AstModule) -> AstScan {
    let mut scan = AstScan::default();
    let mut secret_fns: HashSet<String> = HashSet::from(["__starness_secret__".to_owned()]);
    let mut exec_fns: HashSet<String> = HashSet::new();
    let mut llm_fns: HashSet<String> = HashSet::new();
    let mut acp_fns: HashSet<String> = HashSet::new();
    let mut mcp_stdio_fns: HashSet<String> = HashSet::new();
    let mut mcp_http_fns: HashSet<String> = HashSet::new();
    let mut http_fns: HashSet<String> = HashSet::new();
    let mut decide_fns: HashSet<String> = HashSet::new();

    // First pass: collect `load(...)` statements to track `@starness/*` modules and local aliases.
    collect_loads(
        ast.statement(),
        &mut scan.modules,
        &mut secret_fns,
        &mut exec_fns,
        &mut llm_fns,
        &mut acp_fns,
        &mut mcp_stdio_fns,
        &mut mcp_http_fns,
        &mut http_fns,
        &mut decide_fns,
    );

    let ctx = CallScanCtx {
        secret_fns,
        exec_fns,
        llm_fns,
        acp_fns,
        mcp_stdio_fns,
        mcp_http_fns,
        http_fns,
        decide_fns,
    };

    // Second pass: recursively walk all statements and expressions (including `def` and `lambda`).
    walk_stmt(ast.statement(), &ctx, &mut scan);
    scan
}

struct CallScanCtx {
    secret_fns: HashSet<String>,
    exec_fns: HashSet<String>,
    llm_fns: HashSet<String>,
    acp_fns: HashSet<String>,
    mcp_stdio_fns: HashSet<String>,
    mcp_http_fns: HashSet<String>,
    http_fns: HashSet<String>,
    decide_fns: HashSet<String>,
}

#[allow(clippy::too_many_arguments)]
fn collect_loads(
    stmt: &AstStmt,
    modules: &mut BTreeSet<String>,
    secret_fns: &mut HashSet<String>,
    exec_fns: &mut HashSet<String>,
    llm_fns: &mut HashSet<String>,
    acp_fns: &mut HashSet<String>,
    mcp_stdio_fns: &mut HashSet<String>,
    mcp_http_fns: &mut HashSet<String>,
    http_fns: &mut HashSet<String>,
    decide_fns: &mut HashSet<String>,
) {
    if let StmtP::Load(LoadP { module, args, .. }) = &stmt.node {
        let raw_mod = module.node.as_str();
        if raw_mod.starts_with("@starness/") {
            let normalized = raw_mod.strip_suffix(".star").unwrap_or(raw_mod);
            modules.insert(normalized.to_owned());
            for arg in args {
                let local = arg.local.node.ident.as_str();
                let their = arg.their.node.as_str();
                match (normalized, their) {
                    ("@starness/secrets", "secret") => {
                        secret_fns.insert(local.to_owned());
                    }
                    ("@starness/exec", "exec_spec" | "invoke_cmd") => {
                        exec_fns.insert(local.to_owned());
                    }
                    ("@starness/llm", "invoke_llm" | "llm_model") => {
                        llm_fns.insert(local.to_owned());
                    }
                    ("@starness/acp", "invoke_agent" | "acp_agent") => {
                        acp_fns.insert(local.to_owned());
                    }
                    ("@starness/mcp", "mcp_stdio") => {
                        mcp_stdio_fns.insert(local.to_owned());
                    }
                    ("@starness/mcp", "mcp_http") => {
                        mcp_http_fns.insert(local.to_owned());
                    }
                    ("@starness/http", "http_request" | "invoke_http") => {
                        http_fns.insert(local.to_owned());
                    }
                    (
                        "@starness/decide",
                        "invoke_decision" | "decide_yes_no" | "decide_choose" | "decide_score",
                    ) => {
                        decide_fns.insert(local.to_owned());
                    }
                    _ => {}
                }
            }
        }
    }
    stmt.visit_stmt(|child| {
        collect_loads(
            child,
            modules,
            secret_fns,
            exec_fns,
            llm_fns,
            acp_fns,
            mcp_stdio_fns,
            mcp_http_fns,
            http_fns,
            decide_fns,
        );
    });
}

fn walk_stmt(stmt: &AstStmt, ctx: &CallScanCtx, scan: &mut AstScan) {
    stmt.visit_expr(|expr| walk_expr(expr, ctx, scan));
    stmt.visit_stmt(|child| walk_stmt(child, ctx, scan));
}

fn walk_expr(expr: &AstExpr, ctx: &CallScanCtx, scan: &mut AstScan) {
    if let ExprP::Call(callee, call_args) = &expr.node
        && let ExprP::Identifier(ident) = &callee.node
    {
        let fn_name = ident.node.ident.as_str();
        if ctx.secret_fns.contains(fn_name) {
            extract_secret_call(&call_args.args, scan);
        } else if ctx.exec_fns.contains(fn_name) {
            if let Some(cmd_expr) = find_named_arg(&call_args.args, "cmd")
                && let ExprP::List(items) = &cmd_expr.node
                && let Some(first) = items.first().and_then(expr_as_str)
                && !first.trim().is_empty()
            {
                scan.capability_details
                    .entry("exec".to_owned())
                    .or_default()
                    .insert(first.trim().to_owned());
            }
        } else if ctx.llm_fns.contains(fn_name) {
            if let Some(model) = find_named_arg(&call_args.args, "model").and_then(expr_as_str)
                && !model.trim().is_empty()
            {
                scan.capability_details
                    .entry("llm".to_owned())
                    .or_default()
                    .insert(model.trim().to_owned());
            }
        } else if ctx.acp_fns.contains(fn_name) {
            for key in ["agent", "command", "preset"] {
                if let Some(val) = find_named_arg(&call_args.args, key).and_then(expr_as_str)
                    && !val.trim().is_empty()
                {
                    scan.capability_details
                        .entry("acp".to_owned())
                        .or_default()
                        .insert(val.trim().to_owned());
                }
            }
            if let Some(cmd_expr) = find_named_arg(&call_args.args, "cmd")
                && let ExprP::List(items) = &cmd_expr.node
                && let Some(first) = items.first().and_then(expr_as_str)
                && !first.trim().is_empty()
            {
                scan.capability_details
                    .entry("acp".to_owned())
                    .or_default()
                    .insert(first.trim().to_owned());
            }
        } else if ctx.mcp_stdio_fns.contains(fn_name) {
            if let Some(cmd) = find_named_arg(&call_args.args, "command")
                .or_else(|| find_positional_arg(&call_args.args, 0))
                .and_then(expr_as_str)
                && !cmd.trim().is_empty()
            {
                scan.capability_details
                    .entry("mcp".to_owned())
                    .or_default()
                    .insert(cmd.trim().to_owned());
            }
        } else if ctx.mcp_http_fns.contains(fn_name) {
            if let Some(url) = find_named_arg(&call_args.args, "url")
                .or_else(|| find_positional_arg(&call_args.args, 0))
                .and_then(expr_as_str)
                && !url.trim().is_empty()
            {
                scan.capability_details
                    .entry("mcp".to_owned())
                    .or_default()
                    .insert(summarize_url(url));
            }
        } else if ctx.http_fns.contains(fn_name) {
            if let Some(url) = find_named_arg(&call_args.args, "url").and_then(expr_as_str)
                && !url.trim().is_empty()
            {
                scan.capability_details
                    .entry("http".to_owned())
                    .or_default()
                    .insert(summarize_url(url));
            }
        } else if ctx.decide_fns.contains(fn_name)
            && let Some(model) = find_named_arg(&call_args.args, "model").and_then(expr_as_str)
            && !model.trim().is_empty()
        {
            scan.capability_details
                .entry("decide".to_owned())
                .or_default()
                .insert(model.trim().to_owned());
        }
    }

    expr.visit_expr(|child| walk_expr(child, ctx, scan));
}

fn extract_secret_call(args: &[starlark_syntax::syntax::ast::AstArgument], scan: &mut AstScan) {
    let name_expr = find_positional_arg(args, 0).or_else(|| find_named_arg(args, "name"));
    let Some(name) = name_expr.and_then(expr_as_str) else {
        scan.has_dynamic_secrets = true;
        return;
    };
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return;
    }

    let source = find_named_arg(args, "source")
        .and_then(expr_as_symbol_or_str)
        .map(normalize_secret_source)
        .unwrap_or_else(|| "env".to_owned());

    let service = find_named_arg(args, "service")
        .and_then(expr_as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SECRET_KEYCHAIN_SERVICE.to_owned());

    let optional = find_named_arg(args, "optional")
        .and_then(expr_as_bool)
        .unwrap_or(false);

    scan.secrets.push(SecretRequirement {
        name: trimmed_name.to_owned(),
        source,
        service,
        optional,
    });
}

fn find_positional_arg(
    args: &[starlark_syntax::syntax::ast::AstArgument],
    index: usize,
) -> Option<&AstExpr> {
    let mut pos = 0;
    for arg in args {
        if let ArgumentP::Positional(expr) = &arg.node {
            if pos == index {
                return Some(expr);
            }
            pos += 1;
        }
    }
    None
}

fn find_named_arg<'a>(
    args: &'a [starlark_syntax::syntax::ast::AstArgument],
    name: &str,
) -> Option<&'a AstExpr> {
    for arg in args {
        if let ArgumentP::Named(k, expr) = &arg.node
            && k.node == name
        {
            return Some(expr);
        }
    }
    None
}

fn expr_as_str(expr: &AstExpr) -> Option<&str> {
    match &expr.node {
        ExprP::Literal(AstLiteral::String(s)) => Some(s.node.as_str()),
        _ => None,
    }
}

fn expr_as_symbol_or_str(expr: &AstExpr) -> Option<&str> {
    match &expr.node {
        ExprP::Literal(AstLiteral::String(s)) => Some(s.node.as_str()),
        ExprP::Dot(_, attr) => Some(attr.node.as_str()),
        _ => None,
    }
}

fn expr_as_bool(expr: &AstExpr) -> Option<bool> {
    match &expr.node {
        ExprP::Identifier(ident) => match ident.node.ident.as_str() {
            "True" => Some(true),
            "False" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn normalize_secret_source(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "file" => "file".to_owned(),
        "keychain" | "keyring" => "keychain".to_owned(),
        _ => "env".to_owned(),
    }
}

fn summarize_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(after_scheme) = trimmed.strip_prefix("https://").or_else(|| trimmed.strip_prefix("http://")) {
        let host = after_scheme.split('/').next().unwrap_or(after_scheme);
        if !host.is_empty() {
            return host.to_owned();
        }
    }
    trimmed.to_owned()
}

type CapabilityAcc = BTreeMap<(String, String), (BTreeSet<String>, BTreeSet<String>)>;

/// Builds a complete static [`ChartInspection`] from a [`CompiledChart`].
pub fn inspect_compiled_chart(compiled: &CompiledChart) -> ChartInspection {
    let mut state_stats = StateStats {
        total: 0,
        atomic: 0,
        compound: 0,
        parallel: 0,
        final_states: 0,
        history: 0,
        ids: Vec::new(),
        final_ids: Vec::new(),
    };
    let mut events: BTreeSet<String> = BTreeSet::new();
    let mut has_hitl = false;

    // Keyed by `(kind, service)` -> `(states, details)`.
    let mut cap_map: CapabilityAcc = BTreeMap::new();
    let mut ir_secrets: Vec<SecretRequirement> = Vec::new();

    walk_ir_states(
        &compiled.ir.states,
        &mut state_stats,
        &mut events,
        &mut has_hitl,
        &mut cap_map,
        &mut ir_secrets,
    );

    // Attach AST-discovered capability details to matching invoked capabilities.
    let uses_batch = cap_map
        .keys()
        .any(|(kind, _)| kind == "batch");
    for ((kind, _service), (_states, details)) in &mut cap_map {
        if let Some(ast_details) = compiled.ast_scan.capability_details.get(kind) {
            details.extend(ast_details.iter().cloned());
        }
        if kind == "batch" && uses_batch {
            for sub_kind in ["exec", "http", "mcp"] {
                if let Some(sub_details) = compiled.ast_scan.capability_details.get(sub_kind) {
                    for d in sub_details {
                        details.insert(format!("{sub_kind}:{d}"));
                    }
                }
            }
        }
    }

    let capabilities: Vec<CapabilityInfo> = cap_map
        .into_iter()
        .map(|((kind, service), (states, details))| CapabilityInfo {
            kind,
            service,
            states: states.into_iter().collect(),
            details: details.into_iter().collect(),
        })
        .collect();

    // Merge and deduplicate secrets from AST + static IR inputs.
    // Keyed by `(source, service, name)`: `optional` is `true` only if ALL sites mark it optional.
    let mut merged_secrets: HashMap<(String, String, String), SecretRequirement> = HashMap::new();
    for req in compiled
        .ast_scan
        .secrets
        .iter()
        .chain(ir_secrets.iter())
    {
        let key = (req.source.clone(), req.service.clone(), req.name.clone());
        merged_secrets
            .entry(key)
            .and_modify(|existing| {
                existing.optional = existing.optional && req.optional;
            })
            .or_insert_with(|| req.clone());
    }
    let mut secrets: Vec<SecretRequirement> = merged_secrets.into_values().collect();
    secrets.sort_by(|a, b| {
        a.optional
            .cmp(&b.optional)
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.service.cmp(&b.service))
    });

    // Derive `context_schema` from `context_record_type` when present.
    let context_schema = compiled.context_record_type.as_ref().and_then(|ctor| {
        let rendered = ctor.value().to_string();
        parse_type_expr(&rendered)
            .ok()
            .map(|shape| shape.to_json_schema(&compiled.type_registry.shapes))
    });

    ChartInspection {
        id: compiled.ir.id.clone(),
        initial: compiled.ir.initial.as_str().to_owned(),
        modules: compiled.ast_scan.modules.iter().cloned().collect(),
        capabilities,
        secrets,
        has_dynamic_secrets: compiled.ast_scan.has_dynamic_secrets,
        context_schema,
        context_defaults: compiled.ir.context.clone(),
        events: events.into_iter().collect(),
        states: state_stats,
        has_human_in_the_loop: has_hitl,
        mermaid: None,
    }
}

fn service_kind(src: &str) -> &'static str {
    match src {
        BUILTIN_LLM_SERVICE => "llm",
        BUILTIN_ACP_SERVICE => "acp",
        BUILTIN_MCP_SERVICE => "mcp",
        BUILTIN_HTTP_SERVICE => "http",
        BUILTIN_EXEC_SERVICE => "exec",
        BUILTIN_DECIDE_SERVICE => "decide",
        BUILTIN_BATCH_SERVICE => "batch",
        _ => "custom",
    }
}

fn walk_ir_states(
    states: &IndexMap<StateId, StateNodeDef>,
    stats: &mut StateStats,
    events: &mut BTreeSet<String>,
    has_hitl: &mut bool,
    cap_map: &mut CapabilityAcc,
    ir_secrets: &mut Vec<SecretRequirement>,
) {
    for (id, node) in states {
        stats.total += 1;
        stats.ids.push(id.as_str().to_owned());

        let child_states: Option<&IndexMap<StateId, StateNodeDef>> = match &node.kind {
            StateKind::Atomic => {
                stats.atomic += 1;
                if node.invoke.is_empty() && !node.on.is_empty() {
                    *has_hitl = true;
                }
                None
            }
            StateKind::Compound { states, .. } => {
                stats.compound += 1;
                Some(states)
            }
            StateKind::Parallel { states } => {
                stats.parallel += 1;
                Some(states)
            }
            StateKind::Final => {
                stats.final_states += 1;
                stats.final_ids.push(id.as_str().to_owned());
                None
            }
            StateKind::History { .. } => {
                stats.history += 1;
                None
            }
        };

        for tr in &node.on {
            if !tr.event.is_empty() {
                events.insert(tr.event.clone());
            }
        }

        for inv in &node.invoke {
            let kind = service_kind(&inv.src).to_owned();
            let entry = cap_map
                .entry((kind.clone(), inv.src.clone()))
                .or_default();
            entry.0.insert(id.as_str().to_owned());

            collect_ir_secrets(&inv.input, ir_secrets);
            collect_static_invoke_details(&kind, &inv.input, &mut entry.1);
        }

        if let Some(children) = child_states {
            walk_ir_states(children, stats, events, has_hitl, cap_map, ir_secrets);
        }
    }
}

fn collect_ir_secrets(val: &JsonValue, out: &mut Vec<SecretRequirement>) {
    match val {
        JsonValue::Object(map) => {
            if let Some(inner) = map.get(SECRET_MARKER_KEY).and_then(JsonValue::as_object) {
                if let Some(name) = inner
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let source = inner
                        .get("source")
                        .and_then(JsonValue::as_str)
                        .map(normalize_secret_source)
                        .unwrap_or_else(|| "env".to_owned());
                    let service = inner
                        .get("service")
                        .and_then(JsonValue::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(DEFAULT_SECRET_KEYCHAIN_SERVICE)
                        .to_owned();
                    let optional = inner
                        .get("optional")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false);
                    out.push(SecretRequirement {
                        name: name.to_owned(),
                        source,
                        service,
                        optional,
                    });
                }
                return;
            }
            for v in map.values() {
                collect_ir_secrets(v, out);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                collect_ir_secrets(item, out);
            }
        }
        _ => {}
    }
}

fn collect_static_invoke_details(
    kind: &str,
    input: &JsonValue,
    details: &mut BTreeSet<String>,
) {
    let Some(obj) = input.as_object() else {
        return;
    };
    match kind {
        "exec" => {
            if let Some(cmd) = obj
                .get("cmd")
                .and_then(JsonValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                details.insert(cmd.to_owned());
            }
        }
        "llm" | "decide" => {
            if let Some(model) = obj
                .get("model")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                details.insert(model.to_owned());
            }
        }
        "acp" => {
            for key in ["agent", "command", "preset"] {
                if let Some(val) = obj
                    .get(key)
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    details.insert(val.to_owned());
                }
            }
            if let Some(cmd) = obj
                .get("cmd")
                .and_then(JsonValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                details.insert(cmd.to_owned());
            }
        }
        "mcp" => {
            if let Some(server) = obj.get("server").and_then(JsonValue::as_object) {
                if let Some(cmd) = server
                    .get("command")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    details.insert(cmd.to_owned());
                }
                if let Some(url) = server
                    .get("url")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    details.insert(summarize_url(url));
                }
            }
        }
        "http" => {
            if let Some(url) = obj
                .get("url")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                details.insert(summarize_url(url));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::loader::{InMemoryResolver, compile_starlark_str, compile_with_resolver};

    #[test]
    fn inspects_secrets_inside_lambdas_aliases_and_capabilities() {
        let src = r#"
load("@starness/secrets", "SecretSource", sec = "secret")
load("@starness/exec", "exec_spec", "invoke_cmd")
load("@starness/http", "http_request", "invoke_http")
load("@starness/llm", "invoke_llm", "llm_model")

Ctx = record(repo = field(str, "starness-dev/workflows"), approved = field(bool, False))
S = state_space("fetch", "review", "awaiting_human", "notify", "done", "failed")

def build_exec(ctx: Ctx):
    return exec_spec(
        cmd = ["gh", "pr", "diff"],
        env = {
            "GH_TOKEN": sec("GITHUB_TOKEN"),
            "OPTIONAL_KEY": sec("OPTIONAL_TOKEN", optional = True),
        },
    )

chart = statechart(
    id = "pr_audit",
    initial = S.fetch,
    context = Ctx(),
    states = {
        S.fetch: state(
            invoke = invoke_cmd(
                cmd = build_exec,
                on_done = outcome(target = S.review),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.review: state(
            invoke = invoke_llm(
                model = llm_model(
                    model = "gpt-6-luna",
                    api_key = sec("OPENAI_API_KEY", source = SecretSource.keychain),
                ),
                prompt = lambda ctx: "Audit " + ctx.repo,
                on_done = outcome(target = S.awaiting_human),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.awaiting_human: state(
            on = [transition(event = "APPROVE", target = S.notify)],
        ),
        S.notify: state(
            invoke = invoke_http(
                request = lambda ctx: http_request(
                    method = "POST",
                    url = "https://hooks.slack.com/services/T00/B00/XXX",
                    headers = {"Authorization": sec("GITHUB_TOKEN", optional = True)},
                ),
                on_done = outcome(target = S.done),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.done: final_state(output = {"ok": True}),
        S.failed: final_state(output = {"ok": False}),
    },
)
"#;

        let compiled = compile_starlark_str("pr_audit.star", src, None).expect("compile");
        let report = inspect_compiled_chart(&compiled);

        assert_eq!(report.id, "pr_audit");
        assert_eq!(report.initial, "fetch");
        assert!(report.has_human_in_the_loop);
        assert_eq!(report.events, vec!["APPROVE"]);
        assert_eq!(report.states.total, 6);
        assert_eq!(report.states.final_states, 2);
        assert!(!report.has_dynamic_secrets);

        assert_eq!(
            report.modules,
            vec![
                "@starness/exec",
                "@starness/http",
                "@starness/llm",
                "@starness/secrets",
            ]
        );

        // GITHUB_TOKEN is required at one call site and optional at another -> required overall.
        let gh = report
            .secrets
            .iter()
            .find(|s| s.name == "GITHUB_TOKEN")
            .expect("GITHUB_TOKEN detected");
        assert_eq!(gh.source, "env");
        assert!(!gh.optional);

        let openai = report
            .secrets
            .iter()
            .find(|s| s.name == "OPENAI_API_KEY")
            .expect("OPENAI_API_KEY detected");
        assert_eq!(openai.source, "keychain");
        assert!(!openai.optional);

        let opt = report
            .secrets
            .iter()
            .find(|s| s.name == "OPTIONAL_TOKEN")
            .expect("OPTIONAL_TOKEN detected");
        assert!(opt.optional);

        let exec_cap = report
            .capabilities
            .iter()
            .find(|c| c.kind == "exec")
            .expect("exec cap");
        assert_eq!(exec_cap.details, vec!["gh"]);

        let llm_cap = report
            .capabilities
            .iter()
            .find(|c| c.kind == "llm")
            .expect("llm cap");
        assert_eq!(llm_cap.details, vec!["gpt-6-luna"]);

        let http_cap = report
            .capabilities
            .iter()
            .find(|c| c.kind == "http")
            .expect("http cap");
        assert_eq!(http_cap.details, vec!["hooks.slack.com"]);

        let schema = report.context_schema.expect("context_schema derived");
        assert_eq!(schema["properties"]["repo"]["type"], "string");
        assert_eq!(schema["properties"]["approved"]["type"], "boolean");
    }

    #[test]
    fn merges_ast_scans_across_local_load_modules() {
        let helper = r#"
load("@starness/secrets", "secret")
load("@starness/exec", "exec_spec")

def run_git():
    return exec_spec(cmd = ["git", "status"], env = {"HELPER_TOKEN": secret("HELPER_SECRET")})
"#;
        let main = r#"
load("@starness/exec", "invoke_cmd")
load("helper.star", "run_git")

S = state_space("run", "done", "failed")
chart = statechart(
    id = "multi_file",
    initial = S.run,
    states = {
        S.run: state(
            invoke = invoke_cmd(
                cmd = lambda _c: run_git(),
                on_done = outcome(target = S.done),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let mut files = HashMap::new();
        files.insert("helper.star".to_owned(), helper.to_owned());
        let resolver = InMemoryResolver::new(files);
        let compiled =
            compile_with_resolver("main.star", main, "chart", &resolver).expect("compile");
        let report = inspect_compiled_chart(&compiled);

        assert!(!report.has_human_in_the_loop);
        assert!(
            report
                .secrets
                .iter()
                .any(|s| s.name == "HELPER_SECRET" && !s.optional)
        );
        assert!(report.modules.contains(&"@starness/secrets".to_owned()));
        let exec_cap = report
            .capabilities
            .iter()
            .find(|c| c.kind == "exec")
            .expect("exec cap");
        assert_eq!(exec_cap.details, vec!["git"]);
    }
}
