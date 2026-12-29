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
    ArgumentP, AstExpr, AstLiteral, AstStmt, BinOp, ExprP, LoadP, StmtP,
};
use starness_ir::model::ProviderId;
use starness_ir::{
    AcceptedEventInfo, EffectSpec, SECRET_MARKER_KEY, SecretSource, ServiceRef, SimplifiedGraph,
    StateId, StateKind, StateNodeDef,
};

use crate::loader::CompiledChart;

/// Default OS keychain service namespace (matches `@starness/secrets` default).
pub const DEFAULT_SECRET_KEYCHAIN_SERVICE: &str = starness_ir::DEFAULT_KEYCHAIN_SERVICE;

/// A statically discovered `@starness/secrets` requirement or implicit provider API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRequirement {
    pub name: String,
    pub source: SecretSource,
    pub service: String,
    pub optional: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub implicit: bool,
}

/// Best-effort AST hint for a `final_state(output = ...)` entry in a `states = { ... }` dict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalStateOutputAstHint {
    pub state_id: String,
    /// Constructor or function identifier (e.g. `VerifyOutput` from `lambda ctx: VerifyOutput(...)`).
    pub record_or_fn_ident: String,
}

/// Best-effort AST hint for an `invoke_statechart(...)` call site.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StateChartInvokeAstHint {
    pub state_id: Option<String>,
    pub invoke_id: Option<String>,
    pub chart_ident: Option<String>,
    /// Record constructor or function name returned by `input = ...`.
    pub input_ctor: Option<String>,
    /// Dict literal keys returned by `input = lambda ctx: { ... }` or `input = { ... }`.
    pub input_dict_keys: Vec<String>,
    /// Record type names passed to `statechart_output(ev, RecordType)` in `on_done`.
    pub output_type_checks: BTreeSet<String>,
    /// Final state literals compared against `statechart_final_state(ev)` in `on_done`.
    pub final_state_checks: BTreeSet<String>,
    /// Named `def` functions referenced in `on_done` `guard` / `assign`.
    pub on_done_fn_refs: BTreeSet<String>,
}

/// A statically discovered `@starness/decide` model call site in user `.star` AST.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DecisionModelSite {
    /// Canonical provider key (`"openai"`, `"google"`, `"typesafe"`, `"openrouter"`, `"cloudflare-workers-ai"`).
    pub provider: String,
    /// Literal model string passed by user code.
    pub model: String,
    /// True if a custom `endpoint = ...` argument (other than `None`) was supplied.
    pub has_custom_endpoint: bool,
}

/// A statically discovered `@starness/llm` model call site in user `.star` AST.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LlmModelSite {
    /// Literal model string passed to `invoke_llm(...)` or `llm_model(...)`.
    pub model: String,
    /// True if a custom `endpoint = ...` argument (other than `None`) was supplied.
    pub has_custom_endpoint: bool,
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
    /// keyed by capability kind (`"exec"`, `"llm"`, `"acp"`, `"mcp"`, `"http"`, `"decide"`, `"statechart"`).
    pub capability_details: BTreeMap<String, BTreeSet<String>>,
    /// Best-effort `def fn_name(...) -> RecordType` / `return RecordType(...)` map.
    pub fn_return_ctors: BTreeMap<String, String>,
    /// Best-effort `def fn_name(...)` -> `statechart_output(..., RecordType)` type names.
    pub fn_statechart_output_types: BTreeMap<String, BTreeSet<String>>,
    /// Best-effort `def fn_name(...)` -> `statechart_final_state(...) == "state"` literals.
    pub fn_statechart_final_states: BTreeMap<String, BTreeSet<String>>,
    /// Best-effort `final_state(output = lambda ctx: OutputRecord(...))` hints.
    pub final_state_output_ctors: Vec<FinalStateOutputAstHint>,
    /// Best-effort `statechart(id = "...", context = lambda inp: Ctx(...))` return constructor hints.
    pub statechart_context_ctors: BTreeMap<String, String>,
    /// Best-effort `invoke_statechart(...)` call-site hints.
    pub statechart_invoke_sites: Vec<StateChartInvokeAstHint>,
    /// Literal `@starness/decide` `(provider, model)` call sites for static validation.
    pub decision_model_sites: BTreeSet<DecisionModelSite>,
    /// Literal `@starness/llm` model call sites for static validation.
    pub llm_model_sites: BTreeSet<LlmModelSite>,
    /// True if `invoke_decision` dynamically references `ctx.decision_model`.
    pub uses_ctx_decision_model: bool,
    /// True if `invoke_llm` dynamically references `ctx.model`.
    pub uses_ctx_llm_model: bool,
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
        for (k, v) in &other.fn_return_ctors {
            self.fn_return_ctors
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        for (k, v) in &other.fn_statechart_output_types {
            self.fn_statechart_output_types
                .entry(k.clone())
                .or_default()
                .extend(v.iter().cloned());
        }
        for (k, v) in &other.fn_statechart_final_states {
            self.fn_statechart_final_states
                .entry(k.clone())
                .or_default()
                .extend(v.iter().cloned());
        }
        for (k, v) in &other.statechart_context_ctors {
            self.statechart_context_ctors
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        self.final_state_output_ctors
            .extend(other.final_state_output_ctors.iter().cloned());
        self.decision_model_sites
            .extend(other.decision_model_sites.iter().cloned());
        self.llm_model_sites
            .extend(other.llm_model_sites.iter().cloned());
        self.uses_ctx_decision_model |= other.uses_ctx_decision_model;
        self.uses_ctx_llm_model |= other.uses_ctx_llm_model;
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

/// Declared terminal output schema on a `final_state(...)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalOutputInfo {
    pub state: String,
    pub record_type: String,
    pub schema: JsonValue,
}

/// Summary of an invoked child `StateChart` (`invoke_statechart(...)`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildStateChartInfo {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoke_id: Option<String>,
    pub chart_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<JsonValue>,
    pub final_states: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminal_outputs: Vec<TerminalOutputInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<JsonValue>,
}

/// Complete static inspection report for a compiled `.star` statechart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChartInspection {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub initial: String,
    pub modules: Vec<String>,
    pub capabilities: Vec<CapabilityInfo>,
    pub secrets: Vec<SecretRequirement>,
    pub has_dynamic_secrets: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<JsonValue>,
    pub context_schema: Option<JsonValue>,
    pub context_defaults: JsonValue,
    pub events: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_events: Vec<AcceptedEventInfo>,
    pub states: StateStats,
    pub has_human_in_the_loop: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminal_outputs: Vec<TerminalOutputInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_statecharts: Vec<ChildStateChartInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mermaid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simplified_graph: Option<SimplifiedGraph>,
}

/// Scans a single parsed user `.star` `AstModule` for imports, `secret(...)` calls, and
/// best-effort capability details. Built-in `@starness/*` modules should be skipped by callers.
pub fn scan_ast_module(ast: &AstModule) -> AstScan {
    let mut scan = AstScan::default();
    let mut secret_fns: HashSet<String> = HashSet::new();
    let mut exec_fns: HashSet<String> = HashSet::new();
    let mut llm_fns: HashSet<String> = HashSet::new();
    let mut acp_fns: HashSet<String> = HashSet::new();
    let mut acp_preset_fns: HashMap<String, &'static str> = HashMap::new();
    let mut mcp_stdio_fns: HashSet<String> = HashSet::new();
    let mut mcp_http_fns: HashSet<String> = HashSet::new();
    let mut mcp_server_fns: HashSet<String> = HashSet::new();
    let mut http_fns: HashSet<String> = HashSet::new();
    let mut decide_fns: HashSet<String> = HashSet::new();
    let mut decide_provider_fns: HashMap<String, String> = HashMap::new();
    let mut decide_router_fns: HashSet<String> = HashSet::new();

    // First pass: collect `load(...)` statements to track `@starness/*` modules and local aliases.
    collect_loads(
        ast.statement(),
        &mut scan.modules,
        &mut secret_fns,
        &mut exec_fns,
        &mut llm_fns,
        &mut acp_fns,
        &mut acp_preset_fns,
        &mut mcp_stdio_fns,
        &mut mcp_http_fns,
        &mut mcp_server_fns,
        &mut http_fns,
        &mut decide_fns,
        &mut decide_provider_fns,
        &mut decide_router_fns,
    );

    let ctx = CallScanCtx {
        secret_fns,
        exec_fns,
        llm_fns,
        acp_fns,
        acp_preset_fns,
        mcp_stdio_fns,
        mcp_http_fns,
        mcp_server_fns,
        http_fns,
        decide_fns,
        decide_provider_fns,
        decide_router_fns,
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
    acp_preset_fns: HashMap<String, &'static str>,
    mcp_stdio_fns: HashSet<String>,
    mcp_http_fns: HashSet<String>,
    mcp_server_fns: HashSet<String>,
    http_fns: HashSet<String>,
    decide_fns: HashSet<String>,
    /// Local alias -> canonical provider key (`"openai"`, `"google"`, `"typesafe"`, `"openrouter"`, `"cloudflare-workers-ai"`).
    decide_provider_fns: HashMap<String, String>,
    /// Local alias for `decision_model`.
    decide_router_fns: HashSet<String>,
}

#[allow(clippy::too_many_arguments)]
fn collect_loads(
    stmt: &AstStmt,
    modules: &mut BTreeSet<String>,
    secret_fns: &mut HashSet<String>,
    exec_fns: &mut HashSet<String>,
    llm_fns: &mut HashSet<String>,
    acp_fns: &mut HashSet<String>,
    acp_preset_fns: &mut HashMap<String, &'static str>,
    mcp_stdio_fns: &mut HashSet<String>,
    mcp_http_fns: &mut HashSet<String>,
    mcp_server_fns: &mut HashSet<String>,
    http_fns: &mut HashSet<String>,
    decide_fns: &mut HashSet<String>,
    decide_provider_fns: &mut HashMap<String, String>,
    decide_router_fns: &mut HashSet<String>,
) {
    if let StmtP::Load(LoadP { module, args, .. }) = &stmt.node {
        let raw_mod = module.node.as_str();
        if raw_mod.starts_with("@starness/") {
            let normalized = raw_mod.strip_suffix(".star").unwrap_or(raw_mod);
            modules.insert(normalized.to_owned());
            let canonical_mod = if normalized == "@starness/agents" {
                "@starness/acp"
            } else {
                normalized
            };
            for arg in args {
                let local = arg.local.node.ident.as_str();
                let their = arg.their.node.as_str();
                match (canonical_mod, their) {
                    ("@starness/secrets", "secret") => {
                        secret_fns.insert(local.to_owned());
                    }
                    ("@starness/exec", "exec_spec" | "invoke_cmd") => {
                        exec_fns.insert(local.to_owned());
                    }
                    ("@starness/llm", "invoke_llm" | "llm_model") => {
                        llm_fns.insert(local.to_owned());
                    }
                    ("@starness/acp", "invoke_agent" | "acp_agent" | "agent_spec") => {
                        acp_fns.insert(local.to_owned());
                    }
                    ("@starness/acp", "claude_agent") => {
                        acp_preset_fns.insert(local.to_owned(), "claude");
                    }
                    ("@starness/acp", "codex_agent") => {
                        acp_preset_fns.insert(local.to_owned(), "codex");
                    }
                    ("@starness/acp", "agy_agent") => {
                        acp_preset_fns.insert(local.to_owned(), "agy");
                    }
                    ("@starness/mcp", "mcp_stdio_server") => {
                        mcp_stdio_fns.insert(local.to_owned());
                    }
                    ("@starness/mcp", "mcp_http_server") => {
                        mcp_http_fns.insert(local.to_owned());
                    }
                    ("@starness/mcp", "mcp_server") => {
                        mcp_server_fns.insert(local.to_owned());
                    }
                    ("@starness/http", "http_request" | "invoke_http") => {
                        http_fns.insert(local.to_owned());
                    }
                    ("@starness/decide", "invoke_decision") => {
                        decide_fns.insert(local.to_owned());
                    }
                    ("@starness/decide", "openai_decision") => {
                        decide_provider_fns.insert(local.to_owned(), ProviderId::OpenAi.as_str().to_owned());
                    }
                    ("@starness/decide", "gemini_decision") => {
                        decide_provider_fns.insert(local.to_owned(), ProviderId::Google.as_str().to_owned());
                    }
                    ("@starness/decide", "jev") => {
                        decide_provider_fns.insert(local.to_owned(), ProviderId::TypeSafe.as_str().to_owned());
                    }
                    ("@starness/decide", "openrouter_decision") => {
                        decide_provider_fns.insert(local.to_owned(), ProviderId::OpenRouter.as_str().to_owned());
                    }
                    ("@starness/decide", "cloudflare_decision") => {
                        decide_provider_fns.insert(
                            local.to_owned(),
                            ProviderId::CloudflareWorkersAi.as_str().to_owned(),
                        );
                    }
                    ("@starness/decide", "decision_model") => {
                        decide_router_fns.insert(local.to_owned());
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
            acp_preset_fns,
            mcp_stdio_fns,
            mcp_http_fns,
            mcp_server_fns,
            http_fns,
            decide_fns,
            decide_provider_fns,
            decide_router_fns,
        );
    });
}

fn walk_stmt(stmt: &AstStmt, ctx: &CallScanCtx, scan: &mut AstScan) {
    if let StmtP::Def(def) = &stmt.node {
        let fn_name = def.name.node.ident.clone();
        if let Some(ret_ty) = &def.return_type
            && let ExprP::Identifier(ident) = &ret_ty.node.expr.node
        {
            scan.fn_return_ctors
                .insert(fn_name.clone(), ident.node.ident.clone());
        } else if let Some(ctor) = find_first_return_ctor(&def.body) {
            scan.fn_return_ctors.insert(fn_name.clone(), ctor);
        }
        let mut out_types = BTreeSet::new();
        let mut final_states = BTreeSet::new();
        collect_statechart_ev_checks_in_stmt(&def.body, &mut out_types, &mut final_states);
        if !out_types.is_empty() {
            scan.fn_statechart_output_types
                .entry(fn_name.clone())
                .or_default()
                .extend(out_types);
        }
        if !final_states.is_empty() {
            scan.fn_statechart_final_states
                .entry(fn_name)
                .or_default()
                .extend(final_states);
        }
    }
    stmt.visit_expr(|expr| walk_expr(expr, ctx, scan));
    stmt.visit_stmt(|child| walk_stmt(child, ctx, scan));
}

fn find_first_return_ctor(stmt: &AstStmt) -> Option<String> {
    let mut found = None;
    fn walk(stmt: &AstStmt, found: &mut Option<String>) {
        if found.is_some() {
            return;
        }
        if let StmtP::Return(Some(expr)) = &stmt.node
            && let Some(ctor) = extract_expr_ctor_ident(expr)
        {
            *found = Some(ctor);
            return;
        }
        stmt.visit_stmt(|child| walk(child, found));
    }
    walk(stmt, &mut found);
    found
}

fn extract_expr_ctor_ident(expr: &AstExpr) -> Option<String> {
    match &expr.node {
        ExprP::Call(callee, _) => {
            if let ExprP::Identifier(ident) = &callee.node {
                Some(ident.node.ident.clone())
            } else {
                None
            }
        }
        ExprP::Lambda(lambda) => extract_expr_ctor_ident(&lambda.body),
        ExprP::Identifier(ident) => Some(ident.node.ident.clone()),
        _ => None,
    }
}

fn extract_dict_literal_keys(expr: &AstExpr) -> Vec<String> {
    match &expr.node {
        ExprP::Dict(entries) => entries
            .iter()
            .filter_map(|(k, _)| expr_as_str(k).map(str::to_owned))
            .collect(),
        ExprP::Lambda(lambda) => extract_dict_literal_keys(&lambda.body),
        _ => Vec::new(),
    }
}

fn expr_state_key_name(expr: &AstExpr) -> Option<String> {
    match &expr.node {
        ExprP::Literal(AstLiteral::String(s)) => Some(s.node.clone()),
        ExprP::Dot(_, attr) => Some(attr.node.clone()),
        _ => None,
    }
}

fn is_statechart_final_state_call(expr: &AstExpr) -> bool {
    if let ExprP::Call(callee, _) = &expr.node
        && let ExprP::Identifier(ident) = &callee.node
    {
        ident.node.ident.as_str() == "statechart_final_state"
    } else {
        false
    }
}

fn collect_statechart_ev_checks_in_stmt(
    stmt: &AstStmt,
    out_types: &mut BTreeSet<String>,
    final_states: &mut BTreeSet<String>,
) {
    stmt.visit_expr(|e| collect_statechart_ev_checks_in_expr(e, out_types, final_states));
    stmt.visit_stmt(|s| collect_statechart_ev_checks_in_stmt(s, out_types, final_states));
}

fn collect_statechart_ev_checks_in_expr(
    expr: &AstExpr,
    out_types: &mut BTreeSet<String>,
    final_states: &mut BTreeSet<String>,
) {
    match &expr.node {
        ExprP::Call(callee, args) => {
            if let ExprP::Identifier(ident) = &callee.node
                && ident.node.ident.as_str() == "statechart_output"
                && let Some(rec_arg) = find_named_arg(&args.args, "record_type")
                    .or_else(|| find_positional_arg(&args.args, 1))
                && let ExprP::Identifier(rec_ident) = &rec_arg.node
            {
                out_types.insert(rec_ident.node.ident.clone());
            }
        }
        ExprP::Op(lhs, op, rhs) => {
            match op {
                BinOp::Equal | BinOp::NotEqual => {
                    if is_statechart_final_state_call(lhs)
                        && let Some(s) = expr_as_str(rhs)
                    {
                        final_states.insert(s.to_owned());
                    } else if is_statechart_final_state_call(rhs)
                        && let Some(s) = expr_as_str(lhs)
                    {
                        final_states.insert(s.to_owned());
                    }
                }
                BinOp::In | BinOp::NotIn if is_statechart_final_state_call(lhs) => {
                    match &rhs.node {
                        ExprP::List(items) | ExprP::Tuple(items) => {
                            for item in items {
                                if let Some(s) = expr_as_str(item) {
                                    final_states.insert(s.to_owned());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    expr.visit_expr(|child| collect_statechart_ev_checks_in_expr(child, out_types, final_states));
}

fn collect_on_done_fn_refs(expr: &AstExpr, out: &mut BTreeSet<String>) {
    if let ExprP::Call(callee, args) = &expr.node
        && let ExprP::Identifier(ident) = &callee.node
        && ident.node.ident.as_str() == "outcome"
    {
        for key in ["guard", "assign"] {
            if let Some(arg_expr) = find_named_arg(&args.args, key)
                && let ExprP::Identifier(fn_ident) = &arg_expr.node
            {
                out.insert(fn_ident.node.ident.clone());
            }
        }
    }
    expr.visit_expr(|child| collect_on_done_fn_refs(child, out));
}

fn extract_invoke_statechart_hint(
    state_id: Option<String>,
    call_args: &[starlark_syntax::syntax::ast::AstArgument],
) -> StateChartInvokeAstHint {
    let mut hint = StateChartInvokeAstHint {
        state_id,
        invoke_id: find_named_arg(call_args, "id")
            .and_then(expr_as_str)
            .map(str::to_owned),
        chart_ident: find_named_arg(call_args, "chart").and_then(|e| {
            if let ExprP::Identifier(id) = &e.node {
                Some(id.node.ident.clone())
            } else {
                None
            }
        }),
        ..Default::default()
    };
    if let Some(inp) = find_named_arg(call_args, "input") {
        hint.input_ctor = extract_expr_ctor_ident(inp);
        hint.input_dict_keys = extract_dict_literal_keys(inp);
    }
    if let Some(on_done) = find_named_arg(call_args, "on_done") {
        collect_statechart_ev_checks_in_expr(
            on_done,
            &mut hint.output_type_checks,
            &mut hint.final_state_checks,
        );
        collect_on_done_fn_refs(on_done, &mut hint.on_done_fn_refs);
    }
    hint
}

fn walk_expr(expr: &AstExpr, ctx: &CallScanCtx, scan: &mut AstScan) {
    // Inspect `states = { S.foo: final_state(output = ...), S.bar: state(invoke = invoke_statechart(...)) }`
    if let ExprP::Dict(entries) = &expr.node {
        for (k, v) in entries {
            if let Some(state_name) = expr_state_key_name(k)
                && let ExprP::Call(callee, call_args) = &v.node
                && let ExprP::Identifier(ident) = &callee.node
            {
                let fn_name = ident.node.ident.as_str();
                if fn_name == "final_state"
                    && let Some(out_expr) = find_named_arg(&call_args.args, "output")
                    && let Some(ctor) = extract_expr_ctor_ident(out_expr)
                {
                    scan.final_state_output_ctors.push(FinalStateOutputAstHint {
                        state_id: state_name,
                        record_or_fn_ident: ctor,
                    });
                } else if matches!(fn_name, "state" | "compound_state" | "parallel_state")
                    && let Some(inv_expr) = find_named_arg(&call_args.args, "invoke")
                {
                    fn scan_state_invoke_expr(
                        e: &AstExpr,
                        state_name: &str,
                        scan: &mut AstScan,
                    ) {
                        match &e.node {
                            ExprP::Call(c, a) => {
                                if let ExprP::Identifier(id) = &c.node
                                    && id.node.ident.as_str() == "invoke_statechart"
                                {
                                    scan.statechart_invoke_sites.push(
                                        extract_invoke_statechart_hint(
                                            Some(state_name.to_owned()),
                                            &a.args,
                                        ),
                                    );
                                }
                            }
                            ExprP::List(items) => {
                                for item in items {
                                    scan_state_invoke_expr(item, state_name, scan);
                                }
                            }
                            _ => {}
                        }
                    }
                    scan_state_invoke_expr(inv_expr, &state_name, scan);
                }
            }
        }
    }

    if let ExprP::Call(callee, call_args) = &expr.node
        && let ExprP::Identifier(ident) = &callee.node
    {
        let fn_name = ident.node.ident.as_str();
        if matches!(fn_name, "statechart" | "machine")
            && let Some(id_expr) = find_named_arg(&call_args.args, "id")
            && let Some(chart_id) = expr_as_str(id_expr)
            && let Some(ctx_expr) = find_named_arg(&call_args.args, "context")
            && let Some(ctor) = extract_expr_ctor_ident(ctx_expr)
        {
            scan.statechart_context_ctors
                .insert(chart_id.to_owned(), ctor);
        }
        if fn_name == "invoke_statechart"
            && let Some(chart_expr) = find_named_arg(&call_args.args, "chart")
            && let ExprP::Identifier(cid) = &chart_expr.node
        {
            scan.capability_details
                .entry("statechart".to_owned())
                .or_default()
                .insert(cid.node.ident.clone());
        }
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
            let model_expr = find_named_arg(&call_args.args, "model")
                .or_else(|| find_positional_arg(&call_args.args, 0));
            let has_custom_endpoint = has_non_none_named_arg(&call_args.args, "endpoint");
            let has_explicit_api_key = has_non_none_named_arg(&call_args.args, "api_key");
            if let Some(expr) = model_expr {
                if let Some(model) = expr_as_str(expr)
                    && !model.trim().is_empty()
                {
                    let trimmed = model.trim().to_owned();
                    scan.capability_details
                        .entry("llm".to_owned())
                        .or_default()
                        .insert(trimmed.clone());
                    scan.llm_model_sites.insert(LlmModelSite {
                        model: trimmed.clone(),
                        has_custom_endpoint,
                    });
                    if !has_custom_endpoint
                        && !has_explicit_api_key
                        && let Some(env_var) = infer_llm_api_key_env(&trimmed)
                    {
                        push_implicit_env_secret(scan, env_var);
                    }
                } else if expr_references_ctx_attr(expr, "model") {
                    scan.uses_ctx_llm_model = true;
                }
            }
        } else if let Some(default_cmd) = ctx.acp_preset_fns.get(fn_name) {
            let cmd = find_named_arg(&call_args.args, "command")
                .and_then(expr_as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_cmd);
            scan.capability_details
                .entry("acp".to_owned())
                .or_default()
                .insert(cmd.to_owned());
        } else if ctx.acp_fns.contains(fn_name) {
            for key in ["agent", "command", "preset", "name"] {
                if let Some(val) = find_named_arg(&call_args.args, key).and_then(expr_as_str)
                    && !val.trim().is_empty()
                {
                    scan.capability_details
                        .entry("acp".to_owned())
                        .or_default()
                        .insert(val.trim().to_owned());
                }
            }
            if let Some(pos0) = find_positional_arg(&call_args.args, 0)
                .and_then(expr_as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                scan.capability_details
                    .entry("acp".to_owned())
                    .or_default()
                    .insert(pos0.to_owned());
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
        } else if ctx.mcp_server_fns.contains(fn_name) {
            if let Some(url) = find_named_arg(&call_args.args, "url")
                .and_then(expr_as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                scan.capability_details
                    .entry("mcp".to_owned())
                    .or_default()
                    .insert(summarize_url(url));
            } else if let Some(cmd) = find_named_arg(&call_args.args, "command")
                .and_then(expr_as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                scan.capability_details
                    .entry("mcp".to_owned())
                    .or_default()
                    .insert(cmd.to_owned());
            }
        } else if ctx.http_fns.contains(fn_name) {
            if let Some(url_expr) = find_named_arg(&call_args.args, "url") {
                let first_str = expr_as_str(url_expr).or_else(|| match &url_expr.node {
                    ExprP::List(items) => items.first().and_then(expr_as_str),
                    _ => None,
                });
                if let Some(url) = first_str
                    && !url.trim().is_empty()
                {
                    scan.capability_details
                        .entry("http".to_owned())
                        .or_default()
                        .insert(summarize_url(url));
                }
            }
        } else if let Some(provider) = ctx.decide_provider_fns.get(fn_name) {
            let has_custom_endpoint = has_non_none_named_arg(&call_args.args, "endpoint");
            let has_explicit_api_key = has_non_none_named_arg(&call_args.args, "api_key");
            let has_explicit_account_id = has_non_none_named_arg(&call_args.args, "account_id");
            if !has_custom_endpoint {
                if !has_explicit_api_key
                    && let Some(env_var) = decide_provider_api_key_env(provider)
                {
                    push_implicit_env_secret(scan, env_var);
                }
                if !has_explicit_account_id
                    && ProviderId::parse(provider) == ProviderId::CloudflareWorkersAi
                {
                    push_implicit_env_secret(scan, "CLOUDFLARE_ACCOUNT_ID");
                }
            }
            let model_expr = find_named_arg(&call_args.args, "model")
                .or_else(|| find_positional_arg(&call_args.args, 0));
            if let Some(expr) = model_expr {
                if let Some(model) = expr_as_str(expr)
                    && !model.trim().is_empty()
                {
                    let trimmed = model.trim().to_owned();
                    scan.capability_details
                        .entry("decide".to_owned())
                        .or_default()
                        .insert(trimmed.clone());
                    scan.decision_model_sites.insert(DecisionModelSite {
                        provider: provider.clone(),
                        model: trimmed,
                        has_custom_endpoint,
                    });
                } else if expr_is_none(expr) {
                    if let Some(default_model) =
                        starness_ir::model::default_decision_model_for_provider(
                            &ProviderId::parse(provider),
                        )
                    {
                        scan.decision_model_sites.insert(DecisionModelSite {
                            provider: provider.clone(),
                            model: default_model.to_owned(),
                            has_custom_endpoint,
                        });
                    }
                } else if expr_references_ctx_attr(expr, "decision_model") {
                    scan.uses_ctx_decision_model = true;
                }
            } else if let Some(default_model) =
                starness_ir::model::default_decision_model_for_provider(&ProviderId::parse(provider))
            {
                scan.decision_model_sites.insert(DecisionModelSite {
                    provider: provider.clone(),
                    model: default_model.to_owned(),
                    has_custom_endpoint,
                });
            }
        } else if ctx.decide_router_fns.contains(fn_name) {
            let has_custom_endpoint = has_non_none_named_arg(&call_args.args, "endpoint");
            let has_explicit_api_key = has_non_none_named_arg(&call_args.args, "api_key");
            let model_expr = find_named_arg(&call_args.args, "model")
                .or_else(|| find_positional_arg(&call_args.args, 0));
            if let Some(expr) = model_expr {
                if let Some(model) = expr_as_str(expr)
                    && !model.trim().is_empty()
                {
                    let trimmed = model.trim().to_owned();
                    let inferred = infer_decision_provider(&trimmed).to_owned();
                    scan.capability_details
                        .entry("decide".to_owned())
                        .or_default()
                        .insert(trimmed.clone());
                    scan.decision_model_sites.insert(DecisionModelSite {
                        provider: inferred.clone(),
                        model: trimmed,
                        has_custom_endpoint,
                    });
                    if !has_custom_endpoint
                        && !has_explicit_api_key
                        && let Some(env_var) = decide_provider_api_key_env(&inferred)
                    {
                        push_implicit_env_secret(scan, env_var);
                    }
                } else if expr_references_ctx_attr(expr, "decision_model") {
                    scan.uses_ctx_decision_model = true;
                }
            }
        } else if ctx.decide_fns.contains(fn_name) {
            if let Some(model) = find_named_arg(&call_args.args, "model").and_then(expr_as_str)
                && !model.trim().is_empty()
            {
                scan.capability_details
                    .entry("decide".to_owned())
                    .or_default()
                    .insert(model.trim().to_owned());
            }
            if let Some(provider_expr) = find_named_arg(&call_args.args, "provider") {
                if let Some(model) = expr_as_str(provider_expr)
                    && !model.trim().is_empty()
                {
                    let trimmed = model.trim().to_owned();
                    let inferred = infer_decision_provider(&trimmed).to_owned();
                    scan.capability_details
                        .entry("decide".to_owned())
                        .or_default()
                        .insert(trimmed.clone());
                    scan.decision_model_sites.insert(DecisionModelSite {
                        provider: inferred.clone(),
                        model: trimmed,
                        has_custom_endpoint: false,
                    });
                    if let Some(env_var) = decide_provider_api_key_env(&inferred) {
                        push_implicit_env_secret(scan, env_var);
                    }
                } else if expr_references_ctx_attr(provider_expr, "decision_model") {
                    scan.uses_ctx_decision_model = true;
                }
            }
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
        .unwrap_or(SecretSource::Env);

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
        implicit: false,
    });
}

fn push_implicit_env_secret(scan: &mut AstScan, name: &str) {
    scan.secrets.push(SecretRequirement {
        name: name.to_owned(),
        source: SecretSource::Env,
        service: DEFAULT_SECRET_KEYCHAIN_SERVICE.to_owned(),
        optional: false,
        implicit: true,
    });
}

fn expr_is_none(expr: &AstExpr) -> bool {
    matches!(&expr.node, ExprP::Identifier(ident) if ident.node.ident.as_str() == "None")
}

fn decide_provider_api_key_env(provider: &str) -> Option<&'static str> {
    match ProviderId::parse(provider) {
        ProviderId::TypeSafe => Some("TYPESAFE_API_KEY"),
        ProviderId::Google => Some("GEMINI_API_KEY"),
        ProviderId::OpenAi => Some("OPENAI_API_KEY"),
        ProviderId::OpenRouter => Some("OPENROUTER_API_KEY"),
        ProviderId::CloudflareWorkersAi => Some("CLOUDFLARE_API_TOKEN"),
        _ => None,
    }
}

fn llm_provider_api_key_env(provider: &ProviderId) -> Option<&'static str> {
    match provider {
        ProviderId::OpenAi => Some("OPENAI_API_KEY"),
        ProviderId::Anthropic => Some("ANTHROPIC_API_KEY"),
        ProviderId::Google => Some("GEMINI_API_KEY"),
        ProviderId::FireworksAi => Some("FIREWORKS_API_KEY"),
        ProviderId::Mistral => Some("MISTRAL_API_KEY"),
        ProviderId::Crusoe => Some("CRUSOE_API_KEY"),
        ProviderId::DeepSeek => Some("DEEPSEEK_API_KEY"),
        ProviderId::XAi => Some("XAI_API_KEY"),
        ProviderId::OpenRouter => Some("OPENROUTER_API_KEY"),
        ProviderId::CloudflareWorkersAi => Some("CLOUDFLARE_API_TOKEN"),
        ProviderId::TypeSafe => Some("TYPESAFE_API_KEY"),
        ProviderId::Other(other) => match other.as_str() {
            "groq" => Some("GROQ_API_KEY"),
            "togetherai" | "together" => Some("TOGETHER_API_KEY"),
            "cohere" => Some("COHERE_API_KEY"),
            "perplexity" => Some("PERPLEXITY_API_KEY"),
            _ => None,
        },
    }
}

fn infer_llm_api_key_env(model: &str) -> Option<&'static str> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((prefix, _)) = trimmed.split_once("::") {
        return llm_provider_api_key_env(&ProviderId::parse(prefix));
    }
    if let Some(inferred) = ProviderId::infer_for_llm_model(trimmed) {
        return llm_provider_api_key_env(&inferred);
    }
    if let Some((prefix, _)) = trimmed.split_once('/') {
        return llm_provider_api_key_env(&ProviderId::parse(prefix));
    }
    None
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

fn has_non_none_named_arg(
    args: &[starlark_syntax::syntax::ast::AstArgument],
    name: &str,
) -> bool {
    let Some(expr) = find_named_arg(args, name) else {
        return false;
    };
    !matches!(&expr.node, ExprP::Identifier(ident) if ident.node.ident.as_str() == "None")
}

/// Returns `true` if `expr` contains a `.attr_name` attribute access (e.g. `lambda ctx: ctx.decision_model`).
fn expr_references_ctx_attr(expr: &AstExpr, attr_name: &str) -> bool {
    let mut found = false;
    fn visit(e: &AstExpr, target: &str, found: &mut bool) {
        if *found {
            return;
        }
        if let ExprP::Dot(_, attr) = &e.node
            && attr.node.as_str() == target
        {
            *found = true;
            return;
        }
        e.visit_expr(|child| visit(child, target, found));
    }
    visit(expr, attr_name, &mut found);
    found
}

/// Mirrors `@starness/decide`'s `decision_model(model)` provider auto-inference.
pub fn infer_decision_provider(model: &str) -> &'static str {
    ProviderId::infer_for_decision_model(model)
        .as_static_str()
        .unwrap_or("openai")
}

fn normalize_secret_source(raw: &str) -> SecretSource {
    SecretSource::parse(raw).unwrap_or(SecretSource::Env)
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
    // Keyed by `(source, service, name)`:
    // - `optional` is `true` only if ALL sites mark it optional.
    // - `implicit` is `true` only if ALL sites are implicit (explicit `secret(...)` wins).
    let mut merged_secrets: HashMap<(SecretSource, String, String), SecretRequirement> =
        HashMap::new();
    for req in compiled
        .ast_scan
        .secrets
        .iter()
        .chain(ir_secrets.iter())
    {
        let key = (req.source, req.service.clone(), req.name.clone());
        merged_secrets
            .entry(key)
            .and_modify(|existing| {
                existing.optional = existing.optional && req.optional;
                existing.implicit = existing.implicit && req.implicit;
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

    let input_schema = compiled
        .ir
        .schema
        .input
        .as_ref()
        .map(|inp| inp.json_schema.clone());
    let context_schema = compiled
        .ir
        .schema
        .context
        .as_ref()
        .map(|ctx| ctx.json_schema.clone());
    let event_list: Vec<String> = events.into_iter().collect();
    let accepted_events: Vec<AcceptedEventInfo> = event_list
        .iter()
        .map(|name| {
            let ev_def = compiled.ir.schema.events.get(name);
            AcceptedEventInfo {
                name: name.clone(),
                payload_schema: ev_def
                    .and_then(|d| d.payload_schema.as_ref())
                    .map(|p| p.json_schema.clone()),
                description: ev_def.and_then(|d| d.description.clone()),
            }
        })
        .collect();

    let terminal_outputs: Vec<TerminalOutputInfo> = compiled
        .ir
        .schema
        .final_outputs
        .iter()
        .map(|(state_id, out)| TerminalOutputInfo {
            state: state_id.as_str().to_owned(),
            record_type: out.name.clone(),
            schema: out.json_schema.clone(),
        })
        .collect();

    let mut child_statecharts: Vec<ChildStateChartInfo> = Vec::new();
    collect_child_statecharts_info(&compiled.ir.states, compiled, &mut child_statecharts);

    ChartInspection {
        id: compiled.ir.id.clone(),
        description: compiled.ir.description.clone(),
        initial: compiled.ir.initial.as_str().to_owned(),
        modules: compiled.ast_scan.modules.iter().cloned().collect(),
        capabilities,
        secrets,
        has_dynamic_secrets: compiled.ast_scan.has_dynamic_secrets,
        input_schema,
        context_schema,
        context_defaults: compiled.ir.context.clone(),
        events: event_list,
        accepted_events,
        states: state_stats,
        has_human_in_the_loop: has_hitl,
        terminal_outputs,
        child_statecharts,
        mermaid: None,
        simplified_graph: None,
    }
}

fn collect_child_statecharts_info(
    states: &IndexMap<StateId, StateNodeDef>,
    compiled: &CompiledChart,
    out: &mut Vec<ChildStateChartInfo>,
) {
    for (state_id, node) in states {
        for inv in node.invoke() {
            if let EffectSpec::Statechart {
                chart,
                chart_id,
                budget,
                ..
            } = &inv.effect
                && let Some(child_chart) = compiled.child_chart(*chart, chart_id)
            {
                let input_schema = child_chart
                    .ir
                    .schema
                    .context
                    .as_ref()
                    .map(|ctx| ctx.json_schema.clone());
                let final_states = child_chart
                    .ir
                    .final_state_ids()
                    .into_iter()
                    .map(|s| s.as_str().to_owned())
                    .collect();
                let terminal_outputs = child_chart
                    .ir
                    .schema
                    .final_outputs
                    .iter()
                    .map(|(fs, fo)| TerminalOutputInfo {
                        state: fs.as_str().to_owned(),
                        record_type: fo.name.clone(),
                        schema: fo.json_schema.clone(),
                    })
                    .collect();
                out.push(ChildStateChartInfo {
                    state: state_id.as_str().to_owned(),
                    invoke_id: inv.id.clone(),
                    chart_id: child_chart.ir.id.clone(),
                    input_schema,
                    final_states,
                    terminal_outputs,
                    budget: budget.as_ref().and_then(|b| serde_json::to_value(b).ok()),
                });
            }
        }
        if let Some(children) = node.children() {
            collect_child_statecharts_info(children, compiled, out);
        }
    }
}

fn explicit_human_gate(node: &StateNodeDef) -> Option<bool> {
    if let Some(meta) = node.meta.as_ref().and_then(JsonValue::as_object)
        && let Some(flag) = meta
            .get("human_gate")
            .or_else(|| meta.get("hitl"))
            .and_then(JsonValue::as_bool)
    {
        return Some(flag);
    }
    if node.tags.iter().any(|t| {
        matches!(
            t.as_str(),
            "human-in-the-loop" | "human_gate" | "hitl"
        )
    }) {
        return Some(true);
    }
    None
}

fn walk_ir_states(
    states: &IndexMap<StateId, StateNodeDef>,
    stats: &mut StateStats,
    events: &mut BTreeSet<String>,
    has_hitl: &mut bool,
    cap_map: &mut CapabilityAcc,
    ir_secrets: &mut Vec<SecretRequirement>,
) {
    walk_ir_states_inner(states, stats, events, has_hitl, cap_map, ir_secrets, None);
}

fn walk_ir_states_inner(
    states: &IndexMap<StateId, StateNodeDef>,
    stats: &mut StateStats,
    events: &mut BTreeSet<String>,
    has_hitl: &mut bool,
    cap_map: &mut CapabilityAcc,
    ir_secrets: &mut Vec<SecretRequirement>,
    inherited_human_gate: Option<bool>,
) {
    for (id, node) in states {
        stats.total += 1;
        stats.ids.push(id.as_str().to_owned());

        let node_gate = explicit_human_gate(node);
        let effective_gate = node_gate.or(inherited_human_gate);
        if node_gate == Some(true) {
            *has_hitl = true;
        }
        let child_states: Option<&IndexMap<StateId, StateNodeDef>> = match &node.kind {
            StateKind::Atomic(body) => {
                stats.atomic += 1;
                if effective_gate.is_none()
                    && body.invoke.is_empty()
                    && !body.on.is_empty()
                {
                    *has_hitl = true;
                }
                None
            }
            StateKind::Compound { states, .. } => {
                stats.compound += 1;
                Some(states)
            }
            StateKind::Parallel { states, .. } => {
                stats.parallel += 1;
                Some(states)
            }
            StateKind::Final { .. } => {
                stats.final_states += 1;
                stats.final_ids.push(id.as_str().to_owned());
                None
            }
            StateKind::History { .. } => {
                stats.history += 1;
                None
            }
        };

        for tr in node.on() {
            if !tr.event.is_empty() {
                events.insert(tr.event.clone());
            }
        }

        for inv in node.invoke() {
            let service = inv.service_ref();
            let kind = match &service {
                ServiceRef::Builtin(b) => b.display_kind(),
                ServiceRef::Custom(_) => "custom",
            };
            let entry = cap_map
                .entry((kind.to_owned(), service.as_service_name().to_owned()))
                .or_default();
            entry.0.insert(id.as_str().to_owned());

            inv.effect.walk_literals(&mut |lit| {
                collect_ir_secrets(lit, ir_secrets);
            });
            collect_static_invoke_details(&inv.effect, &mut entry.1);
        }

        if let Some(children) = child_states {
            let child_inherited = if node_gate == Some(false) {
                Some(false)
            } else {
                inherited_human_gate
            };
            walk_ir_states_inner(
                children,
                stats,
                events,
                has_hitl,
                cap_map,
                ir_secrets,
                child_inherited,
            );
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
                        .unwrap_or(SecretSource::Env);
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
                        implicit: false,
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

fn push_non_empty(details: &mut BTreeSet<String>, raw: Option<&str>) {
    if let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        details.insert(s.to_owned());
    }
}

fn collect_static_invoke_details(effect: &EffectSpec, details: &mut BTreeSet<String>) {
    match effect {
        EffectSpec::Exec { spec } => {
            let cmd = spec
                .get_literal_field("cmd")
                .and_then(JsonValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(JsonValue::as_str);
            push_non_empty(details, cmd);
        }
        EffectSpec::Llm { model, .. } => {
            let name = model
                .as_literal()
                .and_then(JsonValue::as_str)
                .or_else(|| model.get_literal_field("model").and_then(JsonValue::as_str));
            push_non_empty(details, name);
        }
        EffectSpec::Decide { provider, .. } => {
            let model = provider
                .get_literal_field("model")
                .and_then(JsonValue::as_str);
            push_non_empty(details, model);
        }
        EffectSpec::Acp { agent, .. } => {
            push_non_empty(
                details,
                agent.get_literal_field("id").and_then(JsonValue::as_str),
            );
            push_non_empty(
                details,
                agent
                    .get_literal_field("command")
                    .and_then(JsonValue::as_str),
            );
        }
        EffectSpec::Mcp { server, tool, .. } => {
            push_non_empty(
                details,
                server.get_literal_field("id").and_then(JsonValue::as_str),
            );
            push_non_empty(
                details,
                server
                    .get_literal_field("command")
                    .and_then(JsonValue::as_str),
            );
            if let Some(url) = server
                .get_literal_field("url")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                details.insert(summarize_url(url));
            }
            push_non_empty(details, tool.as_literal().and_then(JsonValue::as_str));
        }
        EffectSpec::Http { request } => {
            push_non_empty(
                details,
                request
                    .get_literal_field("method")
                    .and_then(JsonValue::as_str),
            );
            if let Some(url) = request
                .get_literal_field("url")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                details.insert(summarize_url(url));
            }
        }
        EffectSpec::Statechart { chart_id, .. } => {
            push_non_empty(details, Some(chart_id.as_str()));
        }
        EffectSpec::Batch { .. } | EffectSpec::Clock { .. } | EffectSpec::Custom { .. } => {}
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
        assert_eq!(gh.source, SecretSource::Env);
        assert!(!gh.optional);

        let openai = report
            .secrets
            .iter()
            .find(|s| s.name == "OPENAI_API_KEY")
            .expect("OPENAI_API_KEY detected");
        assert_eq!(openai.source, SecretSource::Keychain);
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

    #[test]
    fn collect_loads_tracks_agents_alias_mcp_servers_and_canonical_decide_providers() {
        let src = r#"
load("@starness/agents", "agent_spec", "claude_agent", "codex_agent", "agy_agent", "invoke_agent")
load("@starness/mcp", "mcp_stdio_server", "mcp_http_server", "mcp_server", "invoke_mcp")
load("@starness/decide", "gemini_decision", "cloudflare_decision", "decision_model", "invoke_decision", "noul")

_c = claude_agent(id = "rev")
_x = codex_agent(id = "fix")
_a = agy_agent(id = "plan")
_s = agent_spec("claude", read_only = True)
_m1 = mcp_stdio_server(id = "gh", command = "npx", args = [])
_m2 = mcp_http_server(id = "lin", url = "https://mcp.example.com/v1")
_m3 = mcp_server(id = "local", command = "uvx")
_m4 = mcp_server(id = "remote", url = "https://api.example.org/mcp")
_d1 = gemini_decision("gemini-decision-1")
_d2 = cloudflare_decision("clef")
_d3 = decision_model("typesafe/jev-1.14")

S = state_space("work", "done", "failed")
chart = statechart(
    id = "inspect_loads",
    initial = S.work,
    states = {
        S.work: state(
            invoke = invoke_decision(
                provider = _d1,
                evidence = {"ok": True},
                questions = {"q": noul("ok?")},
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("inspect_loads.star", src, None).expect("compile");
        let scan = &compiled.ast_scan;

        assert!(scan.modules.contains("@starness/agents"));
        assert!(scan.modules.contains("@starness/mcp"));
        assert!(scan.modules.contains("@starness/decide"));

        let acp = scan.capability_details.get("acp").expect("acp details");
        assert!(acp.contains("claude"), "acp={acp:?}");
        assert!(acp.contains("codex"), "acp={acp:?}");
        assert!(acp.contains("agy"), "acp={acp:?}");

        let mcp = scan.capability_details.get("mcp").expect("mcp details");
        assert!(mcp.contains("npx"), "mcp={mcp:?}");
        assert!(mcp.contains("mcp.example.com"), "mcp={mcp:?}");
        assert!(mcp.contains("uvx"), "mcp={mcp:?}");
        assert!(mcp.contains("api.example.org"), "mcp={mcp:?}");

        assert!(scan.decision_model_sites.contains(&DecisionModelSite {
            provider: "google".to_owned(),
            model: "gemini-decision-1".to_owned(),
            has_custom_endpoint: false,
        }));
        assert!(scan.decision_model_sites.contains(&DecisionModelSite {
            provider: "cloudflare-workers-ai".to_owned(),
            model: "clef".to_owned(),
            has_custom_endpoint: false,
        }));
        assert!(scan.decision_model_sites.contains(&DecisionModelSite {
            provider: "openrouter".to_owned(),
            model: "typesafe/jev-1.14".to_owned(),
            has_custom_endpoint: false,
        }));

        assert_eq!(infer_decision_provider("gemini-decision-1"), "google");
        assert_eq!(infer_decision_provider("typesafe/jev-1.14"), "openrouter");
        assert_eq!(infer_decision_provider("gpt-6-luna"), "openai");
    }

    #[test]
    fn collect_static_invoke_details_reads_typed_effect_spec_fields() {
        use serde_json::json;
        use starness_ir::{ChildChartId, ValueExpr};

        let mut details = BTreeSet::new();
        collect_static_invoke_details(
            &EffectSpec::Llm {
                model: ValueExpr::Literal(json!({"model": "openai::gpt-5"})),
                prompt: ValueExpr::null(),
                messages: ValueExpr::null(),
                system: ValueExpr::null(),
                system_cache: ValueExpr::null(),
                context: ValueExpr::null(),
                tools: ValueExpr::Literal(json!([])),
                tool_choice: ValueExpr::null(),
                schema: ValueExpr::null(),
                stream: true,
                timeout_ms: None,
            },
            &mut details,
        );
        collect_static_invoke_details(
            &EffectSpec::Llm {
                model: ValueExpr::Literal(json!("anthropic::claude-sonnet-4")),
                prompt: ValueExpr::null(),
                messages: ValueExpr::null(),
                system: ValueExpr::null(),
                system_cache: ValueExpr::null(),
                context: ValueExpr::null(),
                tools: ValueExpr::Literal(json!([])),
                tool_choice: ValueExpr::null(),
                schema: ValueExpr::null(),
                stream: true,
                timeout_ms: None,
            },
            &mut details,
        );
        collect_static_invoke_details(
            &EffectSpec::Decide {
                provider: ValueExpr::Literal(json!({"provider": "google", "model": "gemini-decision-1"})),
                evidence: ValueExpr::null(),
                questions: ValueExpr::null(),
                images: ValueExpr::null(),
                timeout_ms: None,
            },
            &mut details,
        );
        collect_static_invoke_details(
            &EffectSpec::Acp {
                agent: ValueExpr::Literal(json!({"id": "reviewer", "command": "codex"})),
                prompt: ValueExpr::null(),
                context: ValueExpr::null(),
                tools: vec![],
            },
            &mut details,
        );
        collect_static_invoke_details(
            &EffectSpec::Mcp {
                server: ValueExpr::Literal(json!({"id": "github", "command": "npx"})),
                tool: ValueExpr::Literal(json!("create_pr")),
                arguments: ValueExpr::Literal(json!({})),
                check_tool_error: true,
            },
            &mut details,
        );
        collect_static_invoke_details(
            &EffectSpec::Exec {
                spec: ValueExpr::Literal(json!({"cmd": ["cargo", "test"]})),
            },
            &mut details,
        );
        collect_static_invoke_details(
            &EffectSpec::Http {
                request: ValueExpr::Literal(json!({"method": "POST", "url": "https://api.example.com/hook"})),
            },
            &mut details,
        );
        collect_static_invoke_details(
            &EffectSpec::Statechart {
                chart: ChildChartId(0),
                chart_id: "verify_flow".to_owned(),
                input: ValueExpr::null(),
                budget: None,
                max_depth: None,
            },
            &mut details,
        );

        for expected in [
            "openai::gpt-5",
            "anthropic::claude-sonnet-4",
            "gemini-decision-1",
            "reviewer",
            "codex",
            "github",
            "npx",
            "create_pr",
            "cargo",
            "POST",
            "api.example.com",
            "verify_flow",
        ] {
            assert!(details.contains(expected), "missing `{expected}` in {details:?}");
        }
    }

    #[test]
    fn implicit_provider_secrets_are_required_and_explicit_secrets_win() {
        let implicit_src = r#"
load("@starness/decide", "jev", "gemini_decision", "openai_decision", "cloudflare_decision", "invoke_decision", "noul")
load("@starness/llm", "invoke_llm")

S = state_space("triage_jev", "triage_gem", "triage_oai", "triage_cf", "summarize", "done")
chart = statechart(
    id = "provider_defaults",
    initial = S.triage_jev,
    states = {
        S.triage_jev: state(
            invoke = [invoke_decision(
                id = "j",
                provider = jev(),
                evidence = "hello",
                questions = {"ok": noul("ok?")},
                on_done = S.triage_gem,
            )],
        ),
        S.triage_gem: state(
            invoke = [invoke_decision(
                id = "g",
                provider = gemini_decision(),
                evidence = "hello",
                questions = {"ok": noul("ok?")},
                on_done = S.triage_oai,
            )],
        ),
        S.triage_oai: state(
            invoke = [invoke_decision(
                id = "o",
                provider = openai_decision(),
                evidence = "hello",
                questions = {"ok": noul("ok?")},
                on_done = S.triage_cf,
            )],
        ),
        S.triage_cf: state(
            invoke = [invoke_decision(
                id = "cf",
                provider = cloudflare_decision(),
                evidence = "hello",
                questions = {"ok": noul("ok?")},
                on_done = S.summarize,
            )],
        ),
        S.summarize: state(
            invoke = [invoke_llm(
                model = "openai::gpt-5",
                prompt = "Summarize",
                on_done = S.done,
            )],
        ),
        S.done: final_state(),
    },
)
"#;
        let compiled =
            crate::compile_starlark_str("provider_defaults.star", implicit_src, None)
                .expect("compile implicit provider chart");
        let report = inspect_compiled_chart(&compiled);
        for name in [
            "TYPESAFE_API_KEY",
            "GEMINI_API_KEY",
            "OPENAI_API_KEY",
            "CLOUDFLARE_API_TOKEN",
            "CLOUDFLARE_ACCOUNT_ID",
        ] {
            let found = report
                .secrets
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("expected implicit secret `{name}` in {:?}", report.secrets));
            assert!(!found.optional, "`{name}` must be required (optional == false)");
            assert!(found.implicit, "`{name}` must be marked implicit == true");
        }

        let explicit_src = r#"
load("@starness/decide", "jev", "invoke_decision", "noul")
load("@starness/llm", "invoke_llm", "llm_model")
load("@starness/secrets", "secret")

S = state_space("triage", "summarize", "done")
chart = statechart(
    id = "provider_explicit",
    initial = S.triage,
    states = {
        S.triage: state(
            invoke = [invoke_decision(
                id = "j",
                provider = jev(api_key = secret("TYPESAFE_API_KEY")),
                evidence = {"token": secret("EXTRA_TOKEN")},
                questions = {"ok": noul("ok?")},
                on_done = S.summarize,
            )],
        ),
        S.summarize: state(
            invoke = [invoke_llm(
                model = llm_model("openai::gpt-5", api_key = secret("OPENAI_API_KEY")),
                prompt = "Summarize",
                on_done = S.done,
            )],
        ),
        S.done: final_state(),
    },
)
"#;
        let compiled_exp =
            crate::compile_starlark_str("provider_explicit.star", explicit_src, None)
                .expect("compile explicit-secret chart");
        let report_exp = inspect_compiled_chart(&compiled_exp);
        for name in ["TYPESAFE_API_KEY", "OPENAI_API_KEY", "EXTRA_TOKEN"] {
            let found = report_exp
                .secrets
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("expected explicit secret `{name}` in {:?}", report_exp.secrets));
            assert!(!found.optional, "explicit `{name}` must have optional == false");
            assert!(!found.implicit, "explicit `{name}` must have implicit == false");
        }
    }

    #[test]
    fn chart_inspection_populates_description_input_schema_and_accepted_events() {
        let src = r#"
Input = record(
    topic = field(str),
    max_turns = field(int, 3),
)
Ctx = record(
    topic = field(str, ""),
    note = field(str, ""),
)
ApprovePayload = record(
    note = field(str),
)
S = state_space("reviewing", "done")

chart = statechart(
    id = "typed_inspect_test",
    description = "Review workflow",
    initial = S.reviewing,
    input = Input,
    context = lambda inp: Ctx(topic = inp.topic),
    events = {
        "APPROVE": ApprovePayload,
        "CANCEL": None,
    },
    states = {
        S.reviewing: state(
            description = "Waiting for approval",
            on = [
                transition(event = "APPROVE", target = S.done),
                transition(event = "CANCEL", target = S.done),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
        let compiled =
            crate::compile_starlark_str("typed_inspect.star", src, None).expect("compile chart");
        let mut inspection = inspect_compiled_chart(&compiled);
        inspection.simplified_graph = Some(starness_ir::simplify_machine(&compiled.ir));

        assert_eq!(inspection.description.as_deref(), Some("Review workflow"));
        let inp_schema = inspection.input_schema.as_ref().expect("input_schema");
        assert_eq!(inp_schema["required"], serde_json::json!(["topic"]));
        let approve = inspection
            .accepted_events
            .iter()
            .find(|e| e.name == "APPROVE")
            .expect("APPROVE event");
        assert!(approve.payload_schema.is_some());
        let cancel = inspection
            .accepted_events
            .iter()
            .find(|e| e.name == "CANCEL")
            .expect("CANCEL event");
        assert!(cancel.payload_schema.is_none());

        let roundtrip: ChartInspection =
            serde_json::from_str(&serde_json::to_string(&inspection).unwrap()).unwrap();
        assert_eq!(roundtrip, inspection);
    }
}
