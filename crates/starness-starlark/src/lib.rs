//! Starlark DSL, static typechecker, and multi-file loader for `starness`.

pub mod dsl;
pub mod eval;
pub mod inspect;
pub mod loader;
pub mod schema;
pub mod stdlib;
pub mod testing;
pub mod types;

pub use dsl::{builtin_module_globals, chart_dialect, chart_globals, register_dsl};
pub use eval::{
    CompiledEvalSuite, EvalCaseSpec, EvalDatasetSpec, EvalEventStep, EvalGraderSpec,
    EvalSuiteSpecData, FrozenStarlarkEvalSuite, StarlarkEvalSuite,
};
pub use inspect::{
    AstScan, CapabilityInfo, ChartInspection, ChildStateChartInfo, DecisionModelSite, LlmModelSite,
    SecretRequirement, StateStats, TerminalOutputInfo, infer_decision_provider,
    inspect_compiled_chart, scan_ast_module,
};
pub use loader::{
    CallableArity, ChartCompileError, CompiledAgentTool, CompiledArtifact, CompiledCallable,
    CompiledChart, FsResolver, InMemoryResolver, SourceResolver, StarlarkDiagnostic,
    StarlarkErrorDetail, compile_eval_suite_file,
    compile_eval_suite_str, compile_eval_suite_with_resolver, compile_starlark_artifact_file,
    compile_starlark_artifact_file_with_source, compile_starlark_file, compile_starlark_str,
    compile_test_suite_file, compile_test_suite_str, compile_test_suite_with_resolver,
    compile_with_resolver, extract_callable_name,
};
pub use schema::{
    TypeRegistry, alloc_plain_json, instantiate_record_with_registry, parse_type_expr,
    with_active_type_registry,
};
pub use starness_ir::{RecordFieldShape, TypeShape};
pub use stdlib::{
    ACP_MODULE_ID, BUILTIN_ACP_SERVICE, BUILTIN_BATCH_SERVICE, BUILTIN_DECIDE_SERVICE,
    BUILTIN_EXEC_SERVICE, BUILTIN_HTTP_SERVICE, BUILTIN_LLM_SERVICE, BUILTIN_MCP_SERVICE,
    BUILTIN_MODULES, BUILTIN_STATECHART_SERVICE, BuiltinModuleSpec, DECIDE_MODULE_ID,
    EVAL_MODULE_ID, EXEC_MODULE_ID, HTTP_MODULE_ID, LLM_MODULE_ID, MCP_MODULE_ID,
    PRICING_MODULE_ID, SECRETS_MODULE_ID, STATECHART_MODULE_ID, TEST_MODULE_ID,
    is_builtin_service, resolve_builtin_module,
};
pub use testing::{
    AcpStubOutput, CompiledTestSuite, DecideStubOutput, DecisionAnswerVal, ExecStubOutput,
    Expectation, FrozenStarlarkTestSuite, HttpStubOutput, InvokeKind, LlmStubOutput, McpStubOutput,
    ScenarioSpec, ScenarioStep, StarlarkTestSuite, StateChartStubOutput, StubError, StubKey,
    StubPayload, StubPlan, StubResult, StubSpec, StubUsage, TestSuiteSpecData, ToolCallVal,
};
pub use types::{
    ArtifactMode, FrozenStarlarkMachine, INVOKE_STATECHART_REF_KEY, IrValidationReport,
    SecretInPlainJson, StarlarkAction, StarlarkAfter, StarlarkAgentTool, StarlarkGuard,
    StarlarkInvoke, StarlarkMachine, StarlarkOutcome, StarlarkSecret, StarlarkStateId,
    StarlarkStateNode, StarlarkStateSpace, StarlarkTransition, SymbolOrEnum, value_to_driver_json,
    value_to_plain_json, value_to_plain_json_with_secrets,
};

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use starness_ir::GuardRef;

    use super::*;

    fn workspace_example(rel: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(rel)
    }

    #[test]
    fn order_workflow_example_typechecks_evaluates_and_freezes() {
        let path = workspace_example("tests/fixtures/order_workflow.star");
        let compiled = compile_starlark_file(&path, None).expect("order_workflow.star should compile");

        assert_eq!(compiled.ir.id, "order_workflow");
        assert_eq!(compiled.ir.initial.as_str(), "validating");
        assert_eq!(compiled.callables.len(), 2);
        assert_eq!(compiled.ir.validate(), Ok(()));
    }

    #[test]
    fn passing_raw_string_target_is_rejected_by_static_typechecker_before_eval() {
        let src = r#"
# If evaluation ran, `fail(...)` would execute; static typecheck must reject first!
fail("evaluation must not run")

idle = state_id("idle")
chart = machine(
    id = "bad_target",
    initial = idle,
    states = {
        idle: state(
            on = [
                transition(event = "GO", target = "charging"),
            ],
        ),
    },
)
"#;
        let err = compile_starlark_str("bad_target.star", src, None)
            .expect_err("raw str target must fail static typecheck");
        assert!(
            matches!(err, ChartCompileError::Typecheck(_)),
            "expected static typecheck error, got: {err}"
        );
    }

    #[test]
    fn unknown_named_argument_fails_immediately_in_static_typecheck() {
        let src = r#"
idle = state_id("idle")
chart = machine(
    id = "bad_arg",
    initial = idle,
    states = {
        idle: state(
            on = [
                transition(evnt = "FOO", target = idle),
            ],
        ),
    },
)
"#;
        let err = compile_starlark_str("bad_arg.star", src, None)
            .expect_err("unknown named argument must fail");
        assert!(
            matches!(err, ChartCompileError::Typecheck(_)),
            "expected static typecheck failure, got: {err}"
        );
    }

    #[test]
    fn dangling_state_id_fails_inside_machine_with_span_info() {
        let src = r#"
idle = state_id("idle")
ghost = state_id("ghost")

chart = machine(
    id = "dangling",
    initial = idle,
    states = {
        idle: state(
            on = [
                transition(event = "JUMP", target = ghost),
            ],
        ),
    },
)
"#;
        let err = compile_starlark_str("dangling.star", src, None)
            .expect_err("dangling StateId must fail inside machine(...)");
        let msg = err.to_string();
        assert!(msg.contains("dangling.star:5:"), "expected line/col span in error:\n{msg}");
        assert!(msg.contains("ghost"), "expected undeclared target name in error:\n{msg}");
    }

    #[test]
    fn multi_file_load_resolves_and_typechecks_across_modules() {
        let mut files = HashMap::new();
        files.insert(
            "events.star".to_owned(),
            r#"
OrderEvent = enum("START", "FINISH")
OrderCtx = record(retries = int)
"#
            .to_owned(),
        );

        let main_src = r#"
load("events.star", "OrderEvent", "OrderCtx")

S = state_space("idle", "done")

def bump(ctx: OrderCtx, event: dict) -> OrderCtx:
    return OrderCtx(retries = ctx.retries + 1)

chart = machine(
    id = "multi_file",
    initial = S.idle,
    context = OrderCtx(retries = 0),
    states = {
        S.idle: state(
            on = [
                internal_transition(event = OrderEvent.START, assign = bump),
                transition(event = OrderEvent.FINISH, target = S.done),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(files);
        let compiled = compile_with_resolver("main.star", main_src, "chart", &resolver)
            .expect("multi-file load with enum, record, state_space, and internal_transition should compile");
        assert_eq!(compiled.ir.id, "multi_file");
        assert!(
            compiled.context_record_type.is_some(),
            "expected OrderCtx RecordType to be captured from loaded module"
        );
        assert!(compiled.ir.schema.types.contains_key("OrderCtx"));
        assert!(compiled.ir.schema.types.contains_key("OrderEvent"));
        let ctx_schema = compiled
            .ir
            .schema
            .context
            .as_ref()
            .expect("expected ir.schema.context");
        assert_eq!(ctx_schema.name, "OrderCtx");
        assert_eq!(ctx_schema.json_schema["properties"]["retries"]["type"], "integer");
        assert!(compiled.ir.schema.events.contains_key("START"));
        assert!(compiled.ir.schema.events.contains_key("FINISH"));
    }

    #[test]
    fn guard_combinators_and_named_guards_compile_to_ir() {
        let src = r#"
S = state_space("locked", "unlocked")

def has_pin(ctx: dict, event: dict) -> bool:
    return event.get("pin") == ctx.get("pin")

chart = machine(
    id = "smart_lock",
    initial = S.locked,
    context = {"pin": 1234},
    states = {
        S.locked: state(
            on = [
                transition(
                    event = "UNLOCK",
                    target = S.unlocked,
                    guard = all_of(
                        not_(named_guard("IS_TAMPERED")),
                        any_of(has_pin, "HAS_MASTER_KEY"),
                    ),
                ),
            ],
        ),
        S.unlocked: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("smart_lock.star", src, None)
            .expect("guard combinators should compile");
        let guard = compiled.ir.states[&starness_ir::StateId::from("locked")].on()[0]
            .guard()
            .expect("expected guard");
        assert_eq!(
            guard,
            &GuardRef::AllOf(vec![
                GuardRef::Not(Box::new(GuardRef::Named("IS_TAMPERED".into()))),
                GuardRef::AnyOf(vec![
                    GuardRef::StarlarkSlot(starness_ir::CallableId(0)),
                    GuardRef::Named("HAS_MASTER_KEY".into()),
                ]),
            ])
        );
    }

    #[test]
    fn builtin_virtual_modules_http_exec_acp_resolve_and_typecheck() {
        let src = r#"
load("@starness/http", "HttpMethod", "HttpRequest", "http_request", "invoke_http")
load("@starness/exec", "invoke_cmd")
load("@starness/acp", "acp_agent", "invoke_agent")

Ctx = record(api_url = str, task = str)
S = state_space("fetching", "coding", "testing", "done", "failed")

coder = acp_agent(id = "coder", command = "agy", args = ["acp"], model = "gemini-2.5-pro")

def make_req(ctx: Ctx) -> HttpRequest:
    return http_request(method = HttpMethod.POST, url = ctx.api_url + "/items", json = {"ok": True})

def make_prompt(ctx: Ctx) -> str:
    return "Implement: " + ctx.task

chart = machine(
    id = "builtin_mods",
    initial = S.fetching,
    context = Ctx(api_url = "http://localhost:8080", task = "healthcheck"),
    states = {
        S.fetching: state(
            invoke = invoke_http(request = make_req, on_done = S.coding, on_error = S.failed),
        ),
        S.coding: state(
            invoke = invoke_agent(agent = coder, prompt = make_prompt, on_done = S.testing, on_error = S.failed),
        ),
        S.testing: state(
            invoke = invoke_cmd(cmd = ["echo", "ok"], on_done = S.done, on_error = S.failed),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("builtin_mods.star", src, None)
            .expect("built-in @starness/* modules should typecheck and compile");
        assert_eq!(compiled.callables.len(), 2);
        assert_eq!(
            compiled.ir.states[&starness_ir::StateId::from("fetching")].invoke()[0]
                .service_ref()
                .as_service_name(),
            BUILTIN_HTTP_SERVICE
        );
        assert_eq!(
            compiled.ir.states[&starness_ir::StateId::from("coding")].invoke()[0]
                .service_ref()
                .as_service_name(),
            BUILTIN_ACP_SERVICE
        );
        assert_eq!(
            compiled.ir.states[&starness_ir::StateId::from("testing")].invoke()[0]
                .service_ref()
                .as_service_name(),
            BUILTIN_EXEC_SERVICE
        );
    }

    #[test]
    fn builtin_http_module_rejects_invalid_parameter_types_statically() {
        let src = r#"
load("@starness/http", "http_request")
fail("must fail static typecheck before evaluation")
req = http_request(url = 12345)
"#;
        let err = compile_starlark_str("bad_http.star", src, None)
            .expect_err("non-string url must fail static typecheck");
        assert!(
            matches!(err, ChartCompileError::Typecheck(_)),
            "expected Typecheck error, got: {err}"
        );
    }

    #[test]
    fn agent_mcp_tools_typecheck_and_compile_schemas() {
        let src = r#"
load("@starness/acp", "ArtifactMode", "acp_agent", "artifact_tool", "invoke_agent", "read_tool")

Ctx = record(task = str, test_errors = str)
Plan = record(
    summary = str,
    steps = list[str],
    notes = field(str, ""),
)
Finding = record(severity = str, message = str)
QueryArgs = record(section = str)

planner = acp_agent(id = "planner", command = "agy", args = ["acp"])

def check_plan(ctx: Ctx, plan: Plan) -> str | None:
    if len(plan.steps) == 0:
        return "steps must not be empty"
    return None

def read_errors(ctx: Ctx, args: QueryArgs) -> dict:
    return {"section": args.section, "errors": ctx.test_errors}

S = state_space("planning", "done", "failed")

chart = machine(
    id = "mcp_tools_check",
    initial = S.planning,
    context = Ctx(task = "auth", test_errors = "none"),
    states = {
        S.planning: state(
            invoke = invoke_agent(
                agent = planner,
                prompt = "Plan the task",
                tools = [
                    read_tool(
                        "get_errors",
                        description = "Read test errors",
                        schema = QueryArgs,
                        handler = read_errors,
                    ),
                    artifact_tool(
                        "submit_plan",
                        description = "Submit implementation plan",
                        schema = Plan,
                        mode = ArtifactMode.replace,
                        required = True,
                        validate = check_plan,
                    ),
                    artifact_tool(
                        "report_finding",
                        description = "Append a finding",
                        schema = Finding,
                        mode = ArtifactMode.append,
                        required = False,
                    ),
                ],
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("mcp_tools_check.star", src, None)
            .expect("agent MCP tools should typecheck and compile");
        assert_eq!(compiled.tools.len(), 3);
        let submit = compiled
            .tools
            .iter()
            .find(|t| t.name() == "submit_plan")
            .expect("submit_plan tool");
        assert_eq!(
            submit.input_schema()["required"],
            serde_json::json!(["summary", "steps"])
        );
    }

    #[test]
    fn duplicate_mcp_tool_name_in_invoke_agent_fails_compile() {
        let src = r#"
load("@starness/acp", "acp_agent", "artifact_tool", "invoke_agent")

Plan = record(summary = str)
planner = acp_agent(id = "planner", command = "agy", args = ["acp"])
S = state_space("planning", "done")

chart = machine(
    id = "dup_tools",
    initial = S.planning,
    states = {
        S.planning: state(
            invoke = invoke_agent(
                agent = planner,
                prompt = "Go",
                tools = [
                    artifact_tool("submit_plan", schema = Plan),
                    artifact_tool("submit_plan", schema = Plan),
                ],
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let err = compile_starlark_str("dup_tools.star", src, None)
            .expect_err("duplicate tool names must fail compile");
        assert!(
            err.to_string().contains("duplicate MCP tool name `submit_plan`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn builtin_mcp_client_module_typechecks_and_compiles_stdio_and_http_servers() {
        let src = r#"
load("@starness/mcp", "McpServer", "invoke_mcp", "mcp_http_server", "mcp_stdio_server")

Ctx = record(repo = str, pr_url = field(str, ""))
gh = mcp_stdio_server(id = "github", command = "npx", args = ["-y", "@modelcontextprotocol/server-github"])
linear = mcp_http_server(id = "linear", url = "http://127.0.0.1:9000/mcp")

S = state_space("opening_pr", "updating_ticket", "done", "failed")

chart = machine(
    id = "mcp_client_check",
    initial = S.opening_pr,
    context = Ctx(repo = "floodfx/starness"),
    states = {
        S.opening_pr: state(
            invoke = invoke_mcp(
                server = gh,
                tool = "create_pull_request",
                arguments = lambda ctx: {"repo": ctx.repo, "title": "Release"},
                on_done = outcome(
                    target = S.updating_ticket,
                    assign = lambda ctx, ev: update(ctx, pr_url = str(ev["output"]["data"].get("url", ""))),
                ),
                on_error = S.failed,
            ),
        ),
        S.updating_ticket: state(
            invoke = invoke_mcp(
                server = linear,
                tool = "add_comment",
                arguments = lambda ctx: {"body": ctx.pr_url},
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("mcp_client_check.star", src, None)
            .expect("@starness/mcp should typecheck and compile");
        assert_eq!(compiled.callables.len(), 3);
        assert_eq!(
            compiled.ir.states[&starness_ir::StateId::from("opening_pr")].invoke()[0]
                .service_ref()
                .as_service_name(),
            BUILTIN_MCP_SERVICE
        );
        assert_eq!(
            compiled.ir.states[&starness_ir::StateId::from("opening_pr")].invoke()[0].id.as_deref(),
            Some("github_create_pull_request")
        );
    }

    #[test]
    fn secrets_module_compiles_without_env_and_rejects_secrets_in_context() {
        let valid_src = r#"
load("@starness/secrets", "SecretSource", "secret")
load("@starness/http", "http_request", "invoke_http")
load("@starness/exec", "invoke_cmd")
load("@starness/mcp", "invoke_mcp", "mcp_http_server")

S = state_space("calling_http", "calling_exec", "calling_mcp", "done")

mcp_srv = mcp_http_server(
    id = "remote_mcp",
    url = "https://mcp.example.com",
    headers = {"Authorization": secret("STARNESS_UNSET_MCP_TOKEN", prefix = "Bearer ")},
)

chart = machine(
    id = "secrets_compile_ok",
    initial = S.calling_http,
    states = {
        S.calling_http: state(
            invoke = invoke_http(
                request = http_request(
                    url = "https://api.example.com/v1",
                    headers = {
                        "Authorization": secret(
                            "STARNESS_UNSET_KEYCHAIN_TOKEN",
                            source = SecretSource.keychain,
                            prefix = "Bearer ",
                        ),
                    },
                ),
                on_done = S.calling_exec,
            ),
        ),
        S.calling_exec: state(
            invoke = invoke_cmd(
                cmd = ["echo", "ok"],
                env = {"API_KEY": secret("STARNESS_UNSET_ENV_KEY")},
                on_done = S.calling_mcp,
            ),
        ),
        S.calling_mcp: state(
            invoke = invoke_mcp(
                server = mcp_srv,
                tool = "ping",
                on_done = S.done,
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("secrets_compile_ok.star", valid_src, None)
            .expect("@starness/secrets should compile without resolving env/keychain");
        let starness_ir::EffectSpec::Http { request } =
            &compiled.ir.states[&starness_ir::StateId::from("calling_http")].invoke()[0].effect
        else {
            panic!("expected Http effect");
        };
        let http_input = request.as_literal().expect("static http request");
        assert_eq!(
            http_input["headers"]["Authorization"]["$starness_secret"]["source"],
            "keychain"
        );

        let leaked_ctx_src = r#"
load("@starness/secrets", "secret")

S = state_space("idle")

chart = machine(
    id = "bad_secret_ctx",
    initial = S.idle,
    context = {"api_key": secret("STRIPE_SECRET")},
    states = {
        S.idle: state(),
    },
)
"#;
        let err = compile_starlark_str("bad_secret_ctx.star", leaked_ctx_src, None)
            .expect_err("secret(...) inside `context` must fail validation");
        let msg = format!("{err}");
        assert!(
            msg.contains("context.api_key") && msg.contains("cannot be stored in machine `context`"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn decide_module_typechecks_noul_choice_enum_score_providers_and_helpers() {
        let src = r#"
load(
    "@starness/decide",
    "answer",
    "choice",
    "cloudflare_decision",
    "confidence",
    "gemini_decision",
    "invoke_decision",
    "is_yes",
    "jev",
    "level",
    "noul",
    "openai_decision",
    "openrouter_decision",
    "prob",
    "refused",
    "score",
    "score_value",
    "selected",
)

Team = enum("BILLING", "TECHNICAL", "SECURITY")

Ctx = record(
    ticket = field(str, "Double charged on invoice #42"),
    team = field(str, ""),
    urgency = field(str, ""),
    urgency_raw = field(float, 0.0),
)

_gemini = gemini_decision()
_openai = openai_decision()
_openrouter = openrouter_decision()
_cf = cloudflare_decision()

def high_confidence_refund(ctx: Ctx, ev: dict) -> bool:
    conf = confidence(ev, "team")
    return (
        not refused(ev, "refund")
        and is_yes(ev, "refund")
        and prob(ev, "team") >= 0.8
        and (conf == None or conf >= 0.7)
    )

def save_decision(ctx: Ctx, ev: dict) -> Ctx:
    _raw = answer(ev, "urgency")
    return update(
        ctx,
        team = selected(ev, "team") or "GENERAL",
        urgency = level(ev, "urgency") or "routine",
        urgency_raw = score_value(ev, "urgency") or 0.0,
    )

S = state_space("triaging", "auto_refund", "human_review", "failed")

chart = machine(
    id = "decide_check",
    initial = S.triaging,
    context = Ctx(),
    states = {
        S.triaging: state(
            invoke = invoke_decision(
                provider = jev(),
                evidence = lambda ctx: {"ticket": ctx.ticket},
                questions = {
                    "refund": noul(
                        "Does the customer request a refund?",
                        yes = "Customer explicitly asks for money back.",
                        no = "No refund requested.",
                        threshold = 0.85,
                    ),
                    "team": choice(
                        "Which team owns this ticket?",
                        options = {
                            Team.BILLING: "Invoices, charges, and refunds.",
                            Team.TECHNICAL: "Product bugs and outages.",
                            Team.SECURITY: "Account compromise or vulnerabilities.",
                        },
                    ),
                    "urgency": score(
                        "How urgent is this issue?",
                        levels = ["routine", "today", "urgent", "critical"],
                    ),
                },
                on_done = [
                    outcome(
                        target = S.auto_refund,
                        guard = high_confidence_refund,
                        assign = save_decision,
                    ),
                    outcome(target = S.human_review, assign = save_decision),
                ],
                on_error = S.failed,
            ),
        ),
        S.auto_refund: final_state(),
        S.human_review: final_state(),
        S.failed: final_state(),
    },
)
"#;

        let compiled = compile_starlark_str("decide_check.star", src, None)
            .expect("@starness/decide should statically typecheck and compile");
        let inv = &compiled.ir.states[&starness_ir::StateId::from("triaging")].invoke()[0];
        assert_eq!(inv.service_ref().as_service_name(), BUILTIN_DECIDE_SERVICE);
        assert_eq!(inv.id.as_deref(), Some("typesafe_decision"));
        let starness_ir::EffectSpec::Decide {
            provider,
            questions,
            ..
        } = &inv.effect
        else {
            panic!("expected Decide effect");
        };
        assert_eq!(
            provider.as_literal().unwrap()["api_key"]["$starness_secret"]["name"],
            "TYPESAFE_API_KEY"
        );
        let q = questions.as_literal().unwrap();
        assert_eq!(q["refund"]["kind"], "noul");
        assert_eq!(q["team"]["options"][0][0], "BILLING");
        assert_eq!(q["urgency"]["levels"][3][0], "critical");
    }

    #[test]
    fn llm_module_typechecks_record_schema_derivation_and_rehydration() {
        let src = r#"
load(
    "@starness/llm",
    "LlmModel",
    "ReasoningEffort",
    "invoke_llm",
    "llm_model",
    "llm_structured",
    "llm_text",
)
load("@starness/secrets", "secret")

RiskLevel = enum("LOW", "MEDIUM", "HIGH")
ChangeItem = record(
    component = str,
    summary = str,
    risk = RiskLevel,
)
ReleaseSummary = record(
    headline = str,
    breaking = bool,
    changes = list[ChangeItem],
    notes = field(str, ""),
)

Ctx = record(
    diff = field(str, "feat: add @starness/llm"),
    headline = field(str, ""),
    high_risk_count = field(int, 0),
    plain_text = field(str, ""),
)

writer: LlmModel = llm_model(
    "openai::gpt-4o-mini",
    api_key = secret("OPENAI_API_KEY", optional = True),
    temperature = 0.2,
    max_tokens = 1024,
    top_p = 0.95,
    reasoning_effort = ReasoningEffort.low,
)

def store_structured(ctx: Ctx, ev: dict) -> Ctx:
    parsed = llm_structured(ev, ReleaseSummary)
    risky = [c for c in parsed.changes if c.risk == RiskLevel.HIGH]
    return update(
        ctx,
        headline = parsed.headline,
        high_risk_count = len(risky),
        plain_text = llm_text(ev),
    )

S = state_space("drafting", "summarizing", "done", "failed")

chart = machine(
    id = "llm_compile_check",
    initial = S.drafting,
    context = Ctx(),
    states = {
        S.drafting: state(
            invoke = invoke_llm(
                model = writer,
                system = "Extract structured release notes.",
                prompt = lambda ctx: "Summarize:\n" + ctx.diff,
                context = lambda ctx: {"diff": ctx.diff},
                schema = ReleaseSummary,
                stream = True,
                timeout_ms = 30000,
                on_done = outcome(target = S.summarizing, assign = store_structured),
                on_error = S.failed,
            ),
        ),
        S.summarizing: state(
            invoke = invoke_llm(
                model = "gemini-2.5-flash",
                prompt = lambda ctx: "Write a tweet for: " + ctx.headline,
                schema = {"title": "TweetBox", "type": "object", "properties": {"tweet": {"type": "string"}}},
                stream = False,
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;

        let compiled = compile_starlark_str("llm_compile_check.star", src, None)
            .expect("@starness/llm should statically typecheck and compile");
        let inv = &compiled.ir.states[&starness_ir::StateId::from("drafting")].invoke()[0];
        assert_eq!(inv.service_ref().as_service_name(), BUILTIN_LLM_SERVICE);
        let starness_ir::EffectSpec::Llm { model, schema, .. } = &inv.effect else {
            panic!("expected Llm effect");
        };
        let model_json = model.as_literal().unwrap();
        assert_eq!(model_json["model"], "openai::gpt-4o-mini");
        assert_eq!(model_json["reasoning_effort"], "low");
        assert_eq!(
            model_json["api_key"]["$starness_secret"]["name"],
            "OPENAI_API_KEY"
        );
        let schema_json = schema.as_literal().unwrap();
        assert_eq!(schema_json["name"], "ReleaseSummary");
        assert_eq!(
            schema_json["schema"]["properties"]["changes"]["items"]["properties"]["risk"]["enum"],
            serde_json::json!(["LOW", "MEDIUM", "HIGH"])
        );
        assert_eq!(
            schema_json["schema"]["additionalProperties"],
            serde_json::json!(false)
        );

        let inv2 = &compiled.ir.states[&starness_ir::StateId::from("summarizing")].invoke()[0];
        let starness_ir::EffectSpec::Llm {
            model: model2,
            schema: schema2,
            stream: stream2,
            ..
        } = &inv2.effect
        else {
            panic!("expected Llm effect");
        };
        assert_eq!(model2.as_literal().unwrap()["model"], "gemini-2.5-flash");
        assert_eq!(schema2.as_literal().unwrap()["name"], "TweetBox");
        assert!(!*stream2);
    }

    #[test]
    fn llm_module_typechecks_messages_tools_attachments_and_cache_policies() {
        let src = r#"
load(
    "@starness/llm",
    "CachePolicy",
    "ToolChoice",
    "assistant_msg",
    "LlmAttachment",
    "LlmMessage",
    "attachment",
    "attachments_from",
    "has_tool_calls",
    "invoke_llm",
    "llm_model",
    "llm_text",
    "llm_tool_call",
    "llm_tool_calls",
    "system_msg",
    "tool_def",
    "tool_result",
    "tool_results_msg",
    "user_msg",
)

BashArgs = record(command = str)

Ctx = record(
    messages = field(list[LlmMessage], []),
    pending_call = field(dict | None, None),
    reply = field(str, ""),
)

_sys = system_msg("Be concise.", cache = CachePolicy.ephemeral)
_img: LlmAttachment = attachment(base64 = "AAAA", mime = "image/png", name = "screen.png")
_from_files: list[LlmAttachment] = attachments_from([{"path": "/tmp/a.png", "mime": "image/png", "name": "a.png"}, _img])
_u = user_msg("Inspect this", attachments = _from_files, cache = "5m")
_a = assistant_msg("Sure")
_tr = tool_result({"id": "call_1", "name": "bash"}, {"stdout": "ok"}, cache = CachePolicy.memory)
_batch = tool_results_msg([_tr], cache = "1h")

def record_turn(ctx: Ctx, ev: dict) -> Ctx:
    calls = llm_tool_calls(ev)
    first = llm_tool_call(ev)
    return update(
        ctx,
        messages = ctx.messages + [assistant_msg(ev)],
        pending_call = first if len(calls) > 0 else None,
        reply = llm_text(ev),
    )

S = state_space("thinking", "acting", "done", "failed")

chart = machine(
    id = "llm_multiturn_check",
    initial = S.thinking,
    context = Ctx(messages = [_sys, _u, _a, _batch]),
    states = {
        S.thinking: state(
            invoke = invoke_llm(
                model = llm_model("openai::gpt-4o-mini"),
                system = "You are a coding assistant.",
                system_cache = CachePolicy.ephemeral,
                messages = lambda ctx: ctx.messages,
                tools = [
                    tool_def(
                        "bash",
                        description = "Run a shell command",
                        schema = BashArgs,
                        strict = True,
                        cache = "5m",
                    ),
                ],
                tool_choice = ToolChoice.auto,
                on_done = [
                    outcome(
                        target = S.acting,
                        guard = lambda _ctx, ev: has_tool_calls(ev),
                        assign = record_turn,
                    ),
                    outcome(
                        target = S.done,
                        assign = record_turn,
                    ),
                ],
                on_error = S.failed,
            ),
        ),
        S.acting: final_state(),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;

        let compiled = compile_starlark_str("llm_multiturn_check.star", src, None)
            .expect("@starness/llm multi-turn messages, tools, attachments, and cache should compile");
        let inv = &compiled.ir.states[&starness_ir::StateId::from("thinking")].invoke()[0];
        assert_eq!(inv.service_ref().as_service_name(), BUILTIN_LLM_SERVICE);
        let starness_ir::EffectSpec::Llm {
            system_cache,
            tool_choice,
            tools,
            ..
        } = &inv.effect
        else {
            panic!("expected Llm effect");
        };
        assert_eq!(system_cache.as_literal().unwrap(), "ephemeral");
        assert_eq!(tool_choice.as_literal().unwrap(), "auto");
        let tools_json = tools.as_literal().unwrap();
        assert_eq!(tools_json[0]["name"], "bash");
        assert_eq!(tools_json[0]["strict"], true);
        assert_eq!(tools_json[0]["cache"], "5m");
        assert_eq!(
            tools_json[0]["schema"]["schema"]["properties"]["command"]["type"],
            "string"
        );
    }

    #[test]
    fn static_typechecker_rejects_wrong_arity_on_invoke_callbacks_and_misspelled_tool_call_fields() {
        // 1. `invoke_all(items = ...)` must reject a 2-arg `(ctx, ev)` callback statically
        let bad_batch_arity = r#"
S = state_space("acting", "done")
def bad_items(ctx, ev) -> list[dict]:
    return []
chart: StateMachine = machine(
    id = "bad_batch",
    initial = S.acting,
    context = {},
    states = {
        S.acting: state(
            invoke = invoke_all(items = bad_items, on_done = S.done),
        ),
        S.done: final_state(),
    },
)
"#;
        let err = compile_starlark_str("bad_batch.star", bad_batch_arity, None)
            .expect_err("2-arg invoke_all items callback must fail static typecheck");
        assert!(
            matches!(err, ChartCompileError::Typecheck(_)),
            "expected Typecheck error, got {err:?}"
        );

        // 2. `invoke_llm(messages = ...)` must reject a 2-arg `(ctx, ev)` callback statically
        let bad_llm_arity = r#"
load("@starness/llm", "invoke_llm", "llm_model")
S = state_space("thinking", "done")
def bad_msgs(ctx, ev) -> list:
    return []
chart: StateMachine = machine(
    id = "bad_llm",
    initial = S.thinking,
    context = {},
    states = {
        S.thinking: state(
            invoke = invoke_llm(model = llm_model("gpt-6-luna"), messages = bad_msgs, on_done = S.done),
        ),
        S.done: final_state(),
    },
)
"#;
        let err2 = compile_starlark_str("bad_llm.star", bad_llm_arity, None)
            .expect_err("2-arg invoke_llm messages callback must fail static typecheck");
        assert!(
            matches!(err2, ChartCompileError::Typecheck(_)),
            "expected Typecheck error, got {err2:?}"
        );

        // 3. `llm_tool_calls(ev)` returns typed `list[ToolCall]` — accessing `.arguments` must fail statically
        let bad_tool_call_field = r#"
load("@starness/llm", "llm_tool_calls")
S = state_space("done")
def inspect(ev: dict) -> dict:
    calls = llm_tool_calls(ev)
    return calls[0].arguments
chart: StateMachine = machine(
    id = "bad_field",
    initial = S.done,
    context = {},
    states = { S.done: final_state() },
)
"#;
        let err3 = compile_starlark_str("bad_field.star", bad_tool_call_field, None)
            .expect_err("misspelled `.arguments` on ToolCall must fail static typecheck");
        assert!(
            matches!(err3, ChartCompileError::Typecheck(_)),
            "expected Typecheck error, got {err3:?}"
        );
    }

    #[test]
    fn parallel_state_branches_synthesizes_run_and_done_regions() {
        let src = r#"
load("@starness/acp", "agy_agent", "artifact", "artifact_tool", "claude_agent", "codex_agent", "invoke_agent")
load("@starness/exec", "invoke_cmd")

Verdict = record(low_risk = bool, reason = str)
Ctx = record(
    pr_number = field(str, "123"),
    approvals = field(int, 0),
    dissent = field(list[str], []),
)
S = state_space("reviewing", "merging", "commenting", "merged", "needs_human", "failed")

verdict_tool = artifact_tool("submit_verdict", description = "Record verdict", schema = Verdict, required = True)

def record_verdict(ctx: Ctx, ev: dict) -> Ctx:
    v = artifact(ev, "submit_verdict", Verdict)
    return update(
        ctx,
        approvals = ctx.approvals + (1 if v.low_risk else 0),
        dissent = ctx.dissent + ([] if v.low_risk else [v.reason]),
    )

def has_quorum(ctx: Ctx, _ev: dict) -> bool:
    return ctx.approvals >= 2

def reviewer(agent):
    return invoke_agent(
        agent = agent,
        prompt = lambda ctx: "Review PR #" + ctx.pr_number,
        tools = [verdict_tool],
        on_done = outcome(assign = record_verdict),
    )

chart: StateMachine = machine(
    id = "pr_auto_merge",
    initial = S.reviewing,
    context = Ctx(),
    states = {
        S.reviewing: parallel_state(
            branches = {
                "claude": reviewer(claude_agent(id = "claude")),
                "codex": reviewer(codex_agent(id = "codex")),
                "agy": reviewer(agy_agent(id = "agy")),
            },
            on_done = [
                outcome(target = S.merging, guard = has_quorum),
                outcome(target = S.commenting),
            ],
        ),
        S.merging: state(
            invoke = invoke_cmd(
                cmd = lambda ctx: ["gh", "pr", "merge", ctx.pr_number, "--auto", "--squash"],
                on_done = S.merged,
                on_error = S.failed,
            ),
        ),
        S.commenting: state(
            invoke = invoke_cmd(
                cmd = lambda ctx: ["gh", "pr", "comment", ctx.pr_number, "--body", "\n".join(ctx.dissent)],
                on_done = S.needs_human,
                on_error = S.failed,
            ),
        ),
        S.merged: final_state(output = {"status": "merged"}),
        S.needs_human: final_state(output = {"status": "needs_human"}),
        S.failed: final_state(output = {"status": "failed"}),
    },
)
"#;
        let compiled = compile_starlark_str("pr_quorum.star", src, None)
            .expect("parallel_state(branches=...) should compile and validate");
        let reviewing = compiled
            .ir
            .states
            .get(&starness_ir::StateId::from("reviewing"))
            .expect("reviewing parallel state");
        let starness_ir::StateKind::Parallel {
            states: regions, ..
        } = &reviewing.kind
        else {
            panic!("expected Parallel state, got {:?}", reviewing.kind);
        };
        let claude = regions
            .get(&starness_ir::StateId::from("claude"))
            .expect("synthesized claude region");
        let starness_ir::StateKind::Compound {
            initial,
            states: claude_states,
            ..
        } = &claude.kind
        else {
            panic!("expected Compound region, got {:?}", claude.kind);
        };
        assert_eq!(initial, &starness_ir::StateId::from("claude_run"));
        assert!(claude_states.contains_key(&starness_ir::StateId::from("claude_run")));
        assert!(claude_states.contains_key(&starness_ir::StateId::from("claude_done")));
        assert!(regions.contains_key(&starness_ir::StateId::from("codex")));
        assert!(regions.contains_key(&starness_ir::StateId::from("agy")));
    }

    #[test]
    fn statechart_constructor_and_auto_export_discovery_work() {
        let single_src = r#"
S = state_space("idle", "done")
triage: StateChart = statechart(
    id = "triage",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("triage.star", single_src, None)
            .expect("single StateChart export should auto-discover");
        assert_eq!(compiled.ir.id, "triage");

        let multi_src = r#"
S = state_space("a", "b")
first: StateChart = statechart(id = "first", initial = S.a, states = {S.a: final_state()})
second: StateChart = statechart(id = "second", initial = S.b, states = {S.b: final_state()})
"#;
        let err = compile_starlark_str("multi.star", multi_src, None)
            .expect_err("multiple StateChart exports without `chart` should error");
        assert!(
            matches!(err, ChartCompileError::AmbiguousExport { .. }),
            "expected AmbiguousExport, got {err:?}"
        );
        let picked = compile_starlark_str("multi.star", multi_src, Some("second"))
            .expect("explicit --export should select matching StateChart");
        assert_eq!(picked.ir.id, "second");
    }

    #[test]
    fn json_global_encode_and_decode_work() {
        let src = r#"
S = state_space("idle", "done")
Ctx = record(slug = field(str, ""), encoded = field(str, ""))

INITIAL = json.decode('{"slug":"demo","n":3}')
ENCODED = json.encode({"ok": True, "n": INITIAL["n"]})

def parse_and_encode(ctx: Ctx, ev: dict) -> Ctx:
    parsed = json.decode(ev["raw"])
    return update(ctx, slug = parsed["slug"], encoded = json.encode(parsed))

chart: StateChart = statechart(
    id = "json_test",
    initial = S.idle,
    context = Ctx(slug = INITIAL["slug"], encoded = ENCODED),
    states = {
        S.idle: state(on = [transition(event = "LOAD", target = S.done, assign = parse_and_encode)]),
        S.done: final_state(),
    },
)
"#;
        let compiled = compile_starlark_str("json_test.star", src, None)
            .expect("json.decode/encode should typecheck and compile");
        assert_eq!(compiled.ir.context["slug"], "demo");
        let encoded_val: serde_json::Value =
            serde_json::from_str(compiled.ir.context["encoded"].as_str().unwrap()).unwrap();
        assert_eq!(encoded_val, serde_json::json!({"ok": true, "n": 3}));
        assert_eq!(compiled.callables.len(), 1);
    }

    #[test]
    fn dynamic_invoke_agent_and_provider_neutral_decide_typecheck_and_compile() {
        let src = r#"
load("@starness/acp", "agent_spec", "invoke_agent")
load("@starness/decide", "decision_model", "invoke_decision", "is_yes", "noul")

S = state_space("build", "gate", "done", "failed")
Ctx = record(
    builder = field(str, "claude"),
    decision_model = field(str, "gemini-2.5-flash"),
    cwd = field(str, ""),
)

# Compile-time check of helpers
_ro_claude = agent_spec("claude", read_only = True)
_ro_codex = agent_spec("codex", read_only = True)
_ro_agy = agent_spec("agy", read_only = True)
_gem = decision_model("gemini-2.5-flash")
_oai = decision_model("gpt-6-luna")
_or = decision_model("openai/gpt-6-luna")

chart: StateChart = statechart(
    id = "dynamic_agents_and_decide",
    initial = S.build,
    context = Ctx(),
    states = {
        S.build: state(
            invoke = invoke_agent(
                agent = lambda ctx: agent_spec(ctx.builder, read_only = True, cwd = ctx.cwd or None),
                prompt = "Inspect repo",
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
"#;
        let compiled = compile_starlark_str("dynamic_agents_and_decide.star", src, None)
            .expect("dynamic agent_spec and provider-neutral decide should typecheck and compile");
        assert_eq!(compiled.ir.id, "dynamic_agents_and_decide");
        // Both invoke_agent and invoke_decision should have registered dynamic input callables.
        assert!(compiled.callables.len() >= 2);
    }

    #[test]
    fn invoke_statechart_compiles_validates_types_and_inspects_child_schemas() {
        let child_src = r#"
VerifyCtx = record(
    workspace_dir = field(str, "."),
    force_submit = field(bool, False),
)
VerifyOutput = record(
    submitted = bool,
    reason = field(str, ""),
)
S = state_space("check", "submitted", "needs_rework")
chart = statechart(
    id = "verify_flow",
    initial = S.check,
    context = VerifyCtx(),
    states = {
        S.check: state(
            always = [
                outcome(target = S.submitted, guard = lambda ctx, _ev: ctx.force_submit),
                outcome(target = S.needs_rework),
            ],
        ),
        S.submitted: final_state(output = lambda ctx: VerifyOutput(submitted = True, reason = ctx.workspace_dir)),
        S.needs_rework: final_state(output = VerifyOutput(submitted = False, reason = "retry")),
    },
)
"#;
        let parent_src = r#"
load("flows/verify.star", "VerifyCtx", "VerifyOutput", verify_chart = "chart")

ParentCtx = record(
    workspace_dir = field(str, "/repo"),
    submitted = field(bool, False),
    error = field(str, ""),
)
S = state_space("verify", "done", "rework", "failed")

def is_rework(_c, ev):
    return statechart_final_state(ev) == "needs_rework"

chart = statechart(
    id = "main_orchestrator",
    initial = S.verify,
    context = ParentCtx(),
    states = {
        S.verify: state(
            invoke = invoke_statechart(
                id = "run_verify",
                chart = verify_chart,
                input = lambda ctx: VerifyCtx(workspace_dir = ctx.workspace_dir, force_submit = True),
                budget = budget(max_cost_usd = 0.50),
                on_done = [
                    outcome(
                        target = S.done,
                        guard = lambda _c, ev: statechart_output(ev, VerifyOutput).submitted,
                        assign = lambda ctx, ev: update(ctx, submitted = statechart_output(ev, VerifyOutput).submitted),
                    ),
                    outcome(target = S.rework, guard = is_rework),
                ],
                on_error = outcome(target = S.failed),
            ),
        ),
        S.done: final_state(),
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
            .expect("valid parent+child statecharts should compile");
        assert!(compiled.child_charts_by_id.contains_key("verify_flow"));
        let child = &compiled.child_charts_by_id["verify_flow"];
        assert!(
            child
                .ir
                .schema
                .final_outputs
                .contains_key(&starness_ir::StateId::from("submitted"))
        );
        assert!(
            child
                .ir
                .schema
                .final_outputs
                .contains_key(&starness_ir::StateId::from("needs_rework"))
        );

        let inspected = inspect_compiled_chart(&compiled);
        assert_eq!(inspected.child_statecharts.len(), 1);
        assert_eq!(inspected.child_statecharts[0].chart_id, "verify_flow");
        assert_eq!(inspected.child_statecharts[0].final_states, vec!["submitted", "needs_rework"]);
        assert_eq!(inspected.child_statecharts[0].terminal_outputs.len(), 2);
    }

    #[test]
    fn invoke_statechart_rejects_mismatched_input_output_and_final_state() {
        let child_src = r#"
ChildCtx = record(path = field(str, "."))
ChildOut = record(ok = bool)
WrongOut = record(other = int)
S = state_space("go", "done")
chart = statechart(
    id = "child",
    initial = S.go,
    context = ChildCtx(),
    states = {
        S.go: state(always = outcome(target = S.done)),
        S.done: final_state(output = ChildOut(ok = True)),
    },
)
"#;
        // 1. Unknown static input dict field
        let bad_input = r#"
load("child.star", child_chart = "chart")
S = state_space("run", "done")
chart = statechart(
    id = "p1",
    initial = S.run,
    states = {
        S.run: state(invoke = invoke_statechart(chart = child_chart, input = {"nonexistent": 1}, on_done = S.done)),
        S.done: final_state(),
    },
)
"#;
        let r1 = InMemoryResolver::new(HashMap::from([(
            "child.star".to_owned(),
            child_src.to_owned(),
        )]));
        let err1 = compile_with_resolver("p1.star", bad_input, "chart", &r1)
            .unwrap_err()
            .to_string();
        assert!(err1.contains("unknown input field `nonexistent`"), "got: {err1}");

        // 2. Wrong statechart_output RecordType
        let bad_output = r#"
load("child.star", "WrongOut", child_chart = "chart")
S = state_space("run", "done")
chart = statechart(
    id = "p2",
    initial = S.run,
    states = {
        S.run: state(invoke = invoke_statechart(
            chart = child_chart,
            on_done = outcome(target = S.done, guard = lambda _c, ev: statechart_output(ev, WrongOut).other > 0),
        )),
        S.done: final_state(),
    },
)
"#;
        let r2 = InMemoryResolver::new(HashMap::from([(
            "child.star".to_owned(),
            child_src.to_owned(),
        )]));
        let err2 = compile_with_resolver("p2.star", bad_output, "chart", &r2)
            .unwrap_err()
            .to_string();
        assert!(err2.contains("WrongOut"), "got: {err2}");

        // 3. Invalid statechart_final_state literal
        let bad_final = r#"
load("child.star", child_chart = "chart")
S = state_space("run", "done")
chart = statechart(
    id = "p3",
    initial = S.run,
    states = {
        S.run: state(invoke = invoke_statechart(
            chart = child_chart,
            on_done = outcome(target = S.done, guard = lambda _c, ev: statechart_final_state(ev) == "ghost"),
        )),
        S.done: final_state(),
    },
)
"#;
        let r3 = InMemoryResolver::new(HashMap::from([(
            "child.star".to_owned(),
            child_src.to_owned(),
        )]));
        let err3 = compile_with_resolver("p3.star", bad_final, "chart", &r3)
            .unwrap_err()
            .to_string();
        assert!(err3.contains("ghost"), "got: {err3}");
    }

    #[test]
    fn invoke_statechart_validates_static_input_against_declared_input_schema() {
        let child_src = r#"
ChildIn = record(path = str, retries = field(int, 1))
ChildCtx = record(internal_state = str, count = int)
S = state_space("go", "done")
chart = statechart(
    id = "typed_child",
    initial = S.go,
    input = ChildIn,
    context = lambda inp: ChildCtx(internal_state = inp.path, count = inp.retries),
    states = {
        S.go: state(always = outcome(target = S.done)),
        S.done: final_state(),
    },
)
"#;
        let compile_parent = |parent_input: &str| {
            let parent_src = format!(
                r#"
load("child.star", child_chart = "chart")
S = state_space("run", "done")
chart = statechart(
    id = "parent",
    initial = S.run,
    states = {{
        S.run: state(invoke = invoke_statechart(chart = child_chart, input = {parent_input}, on_done = S.done)),
        S.done: final_state(),
    }},
)
"#
            );
            let resolver = InMemoryResolver::new(HashMap::from([(
                "child.star".to_owned(),
                child_src.to_owned(),
            )]));
            compile_with_resolver("parent.star", &parent_src, "chart", &resolver)
        };

        // Valid dict matching `ChildIn` (NOT `ChildCtx`) passes static validation.
        assert!(
            compile_parent(r#"{"path": "src/", "retries": 3}"#).is_ok(),
            "valid dict matching ChildIn should compile"
        );

        // Passing a `ChildCtx` field name fails because `child.ir.schema.input` takes precedence.
        let ctx_field_err = compile_parent(r#"{"internal_state": "src/"}"#)
            .unwrap_err()
            .to_string();
        assert!(
            ctx_field_err.contains("unknown input field `internal_state`")
                && ctx_field_err.contains("ChildIn"),
            "got: {ctx_field_err}"
        );

        // Wrong field type in static dict fails.
        let wrong_type_err = compile_parent(r#"{"path": "src/", "retries": "three"}"#)
            .unwrap_err()
            .to_string();
        assert!(
            wrong_type_err.contains("invalid input field `retries`")
                && wrong_type_err.contains("ChildIn"),
            "got: {wrong_type_err}"
        );

        // Non-dict literal fails.
        let non_dict_err = compile_parent(r#"["not", "a", "dict"]"#)
            .unwrap_err()
            .to_string();
        assert!(
            non_dict_err.contains("must be `ChildIn` or a dict matching its fields"),
            "got: {non_dict_err}"
        );
    }

    #[test]
    fn invoke_statechart_rejects_unbounded_cycles_and_allows_max_depth() {
        let cycle_src = r#"
S = state_space("run", "done")
inner = statechart(
    id = "loop_chart",
    initial = S.run,
    states = {
        S.run: state(always = outcome(target = S.done)),
        S.done: final_state(),
    },
)
outer = statechart(
    id = "loop_chart",
    initial = S.run,
    states = {
        S.run: state(invoke = invoke_statechart(chart = inner, on_done = S.done)),
        S.done: final_state(),
    },
)
"#;
        let err = compile_starlark_str("cycle.star", cycle_src, Some("outer"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("recursive statechart invocation cycle detected"), "got: {err}");

        let bounded_src = cycle_src.replace(
            "invoke_statechart(chart = inner, on_done = S.done)",
            "invoke_statechart(chart = inner, max_depth = 3, on_done = S.done)",
        );
        compile_starlark_str("bounded.star", &bounded_src, Some("outer"))
            .expect("bounded recursive statechart with max_depth should compile");
    }

    #[test]
    fn invoke_statechart_on_final_validates_child_final_states() {
        let child_src = r#"
S = state_space("work", "approved", "rejected")
chart = statechart(
    id = "review",
    initial = S.work,
    states = {
        S.work: state(on = [transition(event = "OK", target = S.approved), transition(event = "NO", target = S.rejected)]),
        S.approved: final_state(),
        S.rejected: final_state(),
    },
)
"#;
        let resolver = InMemoryResolver::new(HashMap::from([(
            "review.star".to_owned(),
            child_src.to_owned(),
        )]));

        let ok_parent = r#"
load("review.star", ChildS = "S", review_chart = "chart")
S = state_space("run", "ship", "rework", "other")
chart = statechart(
    id = "parent_ok",
    initial = S.run,
    states = {
        S.run: state(
            invoke = invoke_statechart(
                chart = review_chart,
                on_final = {
                    ChildS.approved: outcome(target = S.ship),
                    "rejected": S.rework,
                },
                on_done = S.other,
            ),
        ),
        S.ship: final_state(),
        S.rework: final_state(),
        S.other: final_state(),
    },
)
"#;
        let compiled = compile_with_resolver("parent.star", ok_parent, "chart", &resolver)
            .expect("valid on_final should compile");
        let run_node = compiled
            .ir
            .states
            .get(&starness_ir::StateId::from("run"))
            .expect("run state");
        let on_done = &run_node.invoke()[0].on_done;
        assert_eq!(on_done.len(), 3);
        assert_eq!(
            on_done[0].guard,
            Some(GuardRef::ChildFinalState(starness_ir::StateId::from(
                "approved"
            )))
        );
        assert_eq!(
            on_done[1].guard,
            Some(GuardRef::ChildFinalState(starness_ir::StateId::from(
                "rejected"
            )))
        );
        assert!(on_done[2].guard.is_none());

        let non_final_parent = r#"
load("review.star", ChildS = "S", review_chart = "chart")
S = state_space("run", "ship")
chart = statechart(
    id = "parent_bad",
    initial = S.run,
    states = {
        S.run: state(
            invoke = invoke_statechart(
                chart = review_chart,
                on_final = { ChildS.work: S.ship },
            ),
        ),
        S.ship: final_state(),
    },
)
"#;
        let err = compile_with_resolver("bad.star", non_final_parent, "chart", &resolver)
            .expect_err("non-final state key should be rejected")
            .to_string();
        assert!(err.contains("is not a `final_state`"), "unexpected: {err}");

        let unknown_parent = r#"
load("review.star", review_chart = "chart")
S = state_space("run", "ship")
chart = statechart(
    id = "parent_ghost",
    initial = S.run,
    states = {
        S.run: state(
            invoke = invoke_statechart(
                chart = review_chart,
                on_final = { "aproved": S.ship },
            ),
        ),
        S.ship: final_state(),
    },
)
"#;
        let err = compile_with_resolver("ghost.star", unknown_parent, "chart", &resolver)
            .expect_err("unknown state key should be rejected")
            .to_string();
        assert!(err.contains("did you mean `approved`?"), "unexpected: {err}");
    }

    #[test]
    fn captures_exact_source_spans_hints_and_multiple_errors_in_one_pass() {
        let src = r#"load("@starness/secrets", "secret")
S = state_space("idle", "complete", "compelte", "complet", "orphan")

chart = statechart(
    id = "spanned_multi",
    initial = S.idle,
    context = {
        "api_key": secret("API_KEY"),
    },
    states = {
        S.idle: state(
            on = [
                transition(event = "FINISH", target = S.compelte, guard = state_in(S.complet)),
            ],
        ),
        S.complete: final_state(),
        S.orphan: state(),
    },
)
"#;
        let err = compile_starlark_str("spanned.star", src, None)
            .expect_err("expected spanned IR validation errors");
        let (diags, sources) = err
            .ir_diagnostics()
            .expect("expected ChartCompileError::IrValidation");
        assert!(sources.contains_key("spanned.star"));

        let rendered = err.to_string();
        assert!(rendered.contains("error[secret-taint]:"), "{rendered}");
        assert!(
            rendered.contains("spanned.star:8:"),
            "secret line must point to secret(...) call:\n{rendered}"
        );
        assert!(rendered.contains("error[unknown-target]:"), "{rendered}");
        assert!(
            rendered.contains("spanned.star:13:"),
            "unknown target must point to transition(...):\n{rendered}"
        );
        assert!(rendered.contains("did you mean `complete`?"), "{rendered}");
        assert!(
            rendered.contains("error[unknown-state-in-guard]:"),
            "{rendered}"
        );
        assert!(
            rendered.contains("did you mean `state_in(complete)`?"),
            "{rendered}"
        );
        assert!(rendered.contains("error[unreachable-state]:"), "{rendered}");
        assert!(
            rendered.contains("spanned.star:17:"),
            "unreachable state must point to orphan state:\n{rendered}"
        );
        assert!(
            diags.len() >= 4,
            "expected all 4 errors in one pass, got {}",
            diags.len()
        );
    }

    #[test]
    fn shared_pricing_module_unifies_billing_and_model_pricing_types_across_ai_modules() {
        let src = r#"
load("@starness/pricing", P_Billing = "BillingMode", P_Pricing = "ModelPricing", p_model_pricing = "model_pricing")
load("@starness/llm", L_Billing = "BillingMode", L_Pricing = "ModelPricing", l_model_pricing = "model_pricing", "llm_model")
load("@starness/decide", D_Billing = "BillingMode", D_Pricing = "ModelPricing", d_model_pricing = "model_pricing", "openai_decision")
load("@starness/acp", A_Billing = "BillingMode", A_Pricing = "ModelPricing", a_model_pricing = "model_pricing", "acp_agent")

if P_Billing != L_Billing or P_Billing != D_Billing or P_Billing != A_Billing:
    fail("BillingMode enum identity must be shared across @starness/pricing, llm, decide, acp")

if P_Pricing != L_Pricing or P_Pricing != D_Pricing or P_Pricing != A_Pricing:
    fail("ModelPricing record identity must be shared across @starness/pricing, llm, decide, acp")

shared_rates = l_model_pricing(input_per_million = 1.0, output_per_million = 2.0)
_direct_rates = p_model_pricing(input_per_million = 1.0, output_per_million = 2.0)
_d_rates = d_model_pricing(input_per_million = 1.0, output_per_million = 2.0)
_a_rates = a_model_pricing(input_per_million = 1.0, output_per_million = 2.0)

_llm = llm_model("gpt-6-luna", billing = P_Billing("api"), pricing = shared_rates)
_dec = openai_decision("gpt-6-luna", billing = L_Billing("api"), pricing = shared_rates)
_acp = acp_agent(id = "worker", command = "claude", billing = D_Billing("subscription"), pricing = shared_rates)

CustomModelCfg = record(
    pricing = field(P_Pricing | dict | None, None),
)
_custom_cfg = CustomModelCfg(pricing = shared_rates)

S = state_space("done")
chart = statechart(id = "pricing_shared", initial = S.done, states = {S.done: final_state()})
"#;
        let compiled = compile_starlark_str("pricing_shared.star", src, None)
            .expect("shared pricing module types should unify across llm/decide/acp");
        assert_eq!(compiled.ir.id, "pricing_shared");
    }

    #[test]
    fn lowers_emit_payload_and_final_output_to_typed_usize_slots() {
        let src = r#"
S = state_space("working", "done")
chart = statechart(
    id = "typed_slots",
    initial = S.working,
    context = {"n": 7},
    states = {
        S.working: state(
            entry = [
                emit_event(event = "STATIC", payload = {"ok": True}),
                emit_event(event = "DYNAMIC", payload = lambda ctx: {"n": ctx["n"]}),
            ],
            on = [transition(event = "FINISH", target = S.done)],
        ),
        S.done: final_state(output = lambda ctx: {"final": ctx["n"]}),
    },
)
"#;
        let compiled = compile_starlark_str("typed_slots.star", src, None)
            .expect("typed slot lowering test should compile");
        let entry = compiled.ir.states[&starness_ir::StateId::from("working")].entry();
        assert_eq!(
            entry[0],
            starness_ir::ActionDef::Emit {
                event: "STATIC".to_owned(),
                payload: starness_ir::EmitPayload::Static(serde_json::json!({"ok": true})),
            }
        );
        assert_eq!(
            entry[1],
            starness_ir::ActionDef::Emit {
                event: "DYNAMIC".to_owned(),
                payload: starness_ir::EmitPayload::DynamicSlot(starness_ir::CallableId(0)),
            }
        );
        assert!(compiled.callable(starness_ir::CallableId(0)).is_some());
        assert_eq!(
            compiled.ir.states[&starness_ir::StateId::from("done")].final_output(),
            Some(&starness_ir::FinalOutput::DynamicSlot(starness_ir::CallableId(1)))
        );
        assert!(compiled.callable(starness_ir::CallableId(1)).is_some());
    }

    #[test]
    fn user_modules_cannot_call_internal_starness_hooks_directly() {
        let user_globals = chart_globals();
        for name in user_globals.names() {
            assert!(
                !name.as_str().starts_with("__starness_"),
                "internal hook `{}` leaked into chart_globals()",
                name.as_str()
            );
        }

        let secret_src = r#"tok = __starness_secret__("MY_SECRET")"#;
        let err = compile_starlark_str("direct_secret.star", secret_src, None)
            .expect_err("user code must not access __starness_secret__");
        assert!(
            matches!(err, ChartCompileError::Typecheck(_)),
            "expected Typecheck error for __starness_secret__, got: {err}"
        );

        let suite_src = r#"s = __starness_test_suite__(machine = None, stubs = [], scenarios = [])"#;
        let err = compile_starlark_str("direct_suite.star", suite_src, None)
            .expect_err("user code must not access __starness_test_suite__");
        assert!(
            matches!(err, ChartCompileError::Typecheck(_)),
            "expected Typecheck error for __starness_test_suite__, got: {err}"
        );

        let ok_src = r#"
load("@starness/secrets", "secret")
load("@starness/test", "assert_terminal", "scenario", "suite")
S = state_space("idle", "done")
chart = statechart(
    id = "hook_isolation_ok",
    initial = S.idle,
    states = {
        S.idle: state(on = [transition(event = "GO", target = S.done)]),
        S.done: final_state(),
    },
)
_tok = secret("MY_OPT_SECRET", optional = True)
tests = suite(
    machine = chart,
    scenarios = [scenario(name = "ok", expect = [assert_terminal(S.done)])],
)
"#;
        compile_test_suite_str("hook_isolation_ok_test.star", ok_src, None)
            .expect("loading @starness/secrets and @starness/test must continue to work");
    }

    #[test]
    fn every_builtin_module_entry_resolves_and_freezes_under_builtin_globals() {
        use starlark::environment::Module;
        use starlark::eval::{Evaluator, FileLoader};
        use starlark::syntax::AstModule;

        struct RegistryLoader {
            globals: starlark::environment::Globals,
            dialect: starlark::syntax::Dialect,
        }
        impl FileLoader for RegistryLoader {
            fn load(&self, path: &str) -> starlark::Result<starlark::environment::FrozenModule> {
                let (canon_id, src) = resolve_builtin_module(path)
                    .ok_or_else(|| anyhow::anyhow!("unknown builtin module `{path}`"))?;
                let ast = AstModule::parse(canon_id, src.to_owned(), &self.dialect)
                    .map_err(|e| starlark::Error::new_other(anyhow::anyhow!("{e:#}")))?;
                Module::with_temp_heap(|m| {
                    {
                        let mut eval = Evaluator::new(&m);
                        eval.set_loader(self);
                        eval.eval_module(ast, &self.globals)?;
                    }
                    m.freeze()
                        .map_err(|e| starlark::Error::new_other(anyhow::anyhow!("{e:?}")))
                })
            }
        }

        let loader = RegistryLoader {
            globals: builtin_module_globals(),
            dialect: chart_dialect(),
        };
        assert!(!BUILTIN_MODULES.is_empty());
        for spec in BUILTIN_MODULES {
            assert!(!spec.aliases.is_empty(), "{} must declare at least one alias", spec.id);
            for alias in spec.aliases {
                for variant in [
                    (*alias).to_owned(),
                    format!("{alias}.star"),
                    format!("/{alias}"),
                    format!("/{alias}.star"),
                ] {
                    let (resolved_id, resolved_src) = resolve_builtin_module(&variant)
                        .unwrap_or_else(|| panic!("variant `{variant}` failed to resolve"));
                    assert_eq!(resolved_id, spec.id);
                    assert_eq!(resolved_src, spec.source);
                }
            }
            let frozen = loader
                .load(spec.id)
                .unwrap_or_else(|e| panic!("builtin module `{}` failed to freeze: {e:#}", spec.id));
            assert!(
                frozen.names().next().is_some(),
                "builtin module `{}` exported no symbols",
                spec.id
            );
        }
        assert_eq!(resolve_builtin_module("@starness/does_not_exist"), None);
    }

    #[test]
    fn duplicate_state_in_guards_preserve_both_spans() {
        let src = r#"
S = state_space("p", "a", "a_done", "b", "b_wait", "b_done")
chart = statechart(
    id = "dup_state_in",
    initial = S.p,
    states = {
        S.p: parallel_state(
            states = {
                S.a: compound_state(
                    initial = S.a_done,
                    states = {
                        S.a_done: final_state(),
                    },
                ),
                S.b: compound_state(
                    initial = S.b_wait,
                    states = {
                        S.b_wait: state(
                            on = [
                                transition(event = "E1", target = S.b_done, guard = state_in(S.a_done)),
                                transition(event = "E2", target = S.b_done, guard = state_in(S.a_done)),
                            ],
                        ),
                        S.b_done: final_state(),
                    },
                ),
            },
        ),
    },
)
"#;
        let compiled = compile_starlark_str("dup_state_in.star", src, None)
            .expect("parallel chart with duplicate state_in guards should compile");
        let spans = compiled
            .ir
            .spans
            .state_in_all(&starness_ir::StateId::from("b_wait"), &starness_ir::StateId::from("a_done"));
        assert_eq!(spans.len(), 2, "expected both state_in spans to be preserved: {spans:?}");
        assert_ne!(spans[0].line, spans[1].line);
    }

    #[test]
    fn callable_arity_and_name_captured_at_compile_time() {
        let src = r#"
S = state_space("working", "done")

def one_arg(ctx):
    return {"n": ctx["n"]}

def two_arg(ctx, ev):
    return {"n": ctx["n"] + 1}

def one_or_two(ctx, ev = None):
    return {"n": ctx["n"]}

chart = machine(
    id = "arity_demo",
    initial = S.working,
    context = {"n": 0},
    states = {
        S.working: state(
            entry = [
                emit_event(event = "ONE_OR_TWO", payload = one_or_two),
                emit_event(event = "TWO", payload = two_arg),
            ],
            on = [transition(event = "GO", target = S.done, assign = two_arg)],
        ),
        S.done: final_state(output = one_arg),
    },
)
"#;
        let compiled = compile_starlark_str("arity_demo.star", src, None)
            .expect("arity_demo.star should compile");
        let by_name: HashMap<&str, CallableArity> = compiled
            .callables
            .iter()
            .map(|c| (c.name.as_str(), c.arity))
            .collect();
        assert_eq!(by_name.get("one_arg"), Some(&CallableArity::One));
        assert_eq!(by_name.get("two_arg"), Some(&CallableArity::Two));
        assert_eq!(by_name.get("one_or_two"), Some(&CallableArity::OneOrTwo));
        assert!(compiled.callables.iter().all(|c| !c.name.contains("<function")));
    }

    #[test]
    fn wave4a_stdlib_helpers_handle_canonical_messages_is_error_and_permission_mode_immutably() {
        let src = r#"
load("@starness/llm", "ToolCall", "assistant_msg", "tool_result", "tool_results_msg")
load("@starness/acp", "acp_agent")

canonical_ev = {
    "role": "assistant",
    "parts": [
        {"thought": {"text": "internal thought", "signature": "sig_1"}},
        {"custom": {"provider": "anthropic", "model_name": "claude-haiku-5-5", "data": {"type": "redacted_thinking", "data": "secret_blob"}}},
        {"text": {"text": "Hello "}},
        {"text": {"text": "world!"}},
    ],
}
m_direct = assistant_msg(canonical_ev)
m_wrapped = assistant_msg({"output": {"text": "fallback", "message": canonical_ev}})

tc = ToolCall(id = "call_1", name = "bash", args = {"cmd": "ls"})
tr_default = tool_result(tc, {"stdout": "ok"})
tr_err = tool_result(tc, {"stderr": "boom"}, is_error = True)
tr_batch = tool_results_msg([tr_default, tr_err])

orig_cfg = {"trace": "1"}
agent = acp_agent(
    id = "ro_agent",
    command = "mock-acp",
    permission_mode = "read_only",
    config = orig_cfg,
)

S = state_space("done")
chart = machine(
    id = "wave4a_stdlib_test",
    initial = S.done,
    context = {
        "direct_text": m_direct.text,
        "direct_has_raw": m_direct.raw != None,
        "wrapped_has_raw": m_wrapped.raw != None,
        "default_is_error": tr_default.is_error,
        "err_is_error": tr_err.is_error,
        "batch_len": len(tr_batch.results),
        "orig_cfg_has_perm": "permission_mode" in orig_cfg,
        "agent_perm": agent.config["permission_mode"],
    },
    states = { S.done: final_state() },
)
"#;
        let compiled = compile_starlark_str("wave4a_stdlib_test.star", src, None)
            .expect("wave4a_stdlib_test.star should compile");
        let ctx = &compiled.ir.context;
        assert_eq!(ctx["direct_text"], serde_json::json!("Hello world!"));
        assert_eq!(ctx["direct_has_raw"], serde_json::json!(true));
        assert_eq!(ctx["wrapped_has_raw"], serde_json::json!(true));
        assert_eq!(ctx["default_is_error"], serde_json::json!(false));
        assert_eq!(ctx["err_is_error"], serde_json::json!(true));
        assert_eq!(ctx["batch_len"], serde_json::json!(2));
        assert_eq!(ctx["orig_cfg_has_perm"], serde_json::json!(false));
        assert_eq!(ctx["agent_perm"], serde_json::json!("read_only"));
    }
}
