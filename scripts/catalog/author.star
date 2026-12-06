# Stage 2: Starness Catalog Author — Design (Antigravity) -> Review Design (Codex) -> Implement (Claude) -> Verify Gate -> Review Code (Codex)
#
# Dogfoods a 3-harness ACP team (zero direct LLM API keys needed):
#   1. `load_spec` + `fetch_n8n_reference` — loads verbatim spec + n8n structural digest & line count.
#   2. `design_scope` (Antigravity ACP) -> `review_design` (Codex ACP) — verifies real MCP
#      packages/flags and Starness idioms, scoping a concise blueprint BEFORE writing code.
#   3. `implement_workflow` (Claude ACP builder) — authors `<slug>.star`, `<slug>_test.star`,
#      and optional `<slug>.ui.json` from the approved design.
#   4. `verify_workflow` (deterministic exec gate) — enforces zero `example.com`, dynamic n8n-relative
#      line budget, automatic HITL `.ui.json` check, `starness check`, and `starness test`.
#   5. `review_implementation` (Codex ACP reviewer) — separate verifier harness reviews idiomatic
#      quality, realism, and readability, routing back to the builder if changes are needed.

load(
    "@starness/acp",
    "ArtifactMode",
    "agent_spec",
    "artifact",
    "artifact_tool",
    "claude_agent",
    "invoke_agent",
)
load("@starness/exec", "exec_spec", "invoke_cmd")
load("@starness/http", "HttpMethod", "http_request", "invoke_http")

WorkflowDesign = record(
    states = list[str],
    integrations = list[str],
    secrets = list[str],
    estimated_lines = int,
    do_not_build = list[str],
    summary = str,
)

DesignReview = record(
    approved = bool,
    feedback = str,
)

AuthorReport = record(
    star_path = str,
    test_path = str,
    ui_path = str,
    notes = str,
)

CodeReview = record(
    approved = bool,
    feedback = str,
)

Ctx = record(
    plan_path = field(str, "catalog/plan.json"),
    slug = field(str, ""),
    designer = field(str, "agy"),
    design_reviewer = field(str, "codex"),
    builder = field(str, "claude"),
    code_reviewer = field(str, "codex"),
    max_lines = field(int, 220),
    spec_json = field(str, ""),
    category = field(str, ""),
    n8n_id = field(str, ""),
    n8n_node_count = field(int, 0),
    n8n_line_count = field(int, 0),
    n8n_reference = field(str, ""),
    needs_ui_sheet = field(bool, False),
    design_summary = field(str, ""),
    design_feedback = field(str, ""),
    design_attempts = field(int, 0),
    max_design_attempts = field(int, 2),
    star_path = field(str, ""),
    test_path = field(str, ""),
    ui_path = field(str, ""),
    build_attempts = field(int, 0),
    max_build_attempts = field(int, 3),
    review_rounds = field(int, 0),
    max_review_rounds = field(int, 2),
    last_feedback = field(str, ""),
    error = field(str, ""),
)

S = state_space(
    "load_spec",
    "fetch_n8n_reference",
    "design_scope",
    "review_design",
    "implement_workflow",
    "verify_workflow",
    "review_implementation",
    "done",
    "exhausted",
    "failed",
)

def build_chart() -> StateChart:
    return statechart(
        id = "catalog_author",
        initial = S.load_spec,
        context = Ctx(),
        states = {
            S.load_spec: state(
                invoke = invoke_cmd(
                    cmd = build_load_spec_cmd,
                    on_done = [
                        outcome(target = S.failed, guard = spec_missing, assign = save_missing_spec_error),
                        outcome(target = S.fetch_n8n_reference, guard = has_n8n_id, assign = save_loaded_spec),
                        outcome(target = S.design_scope, assign = save_loaded_spec),
                    ],
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.fetch_n8n_reference: state(
                invoke = invoke_http(
                    request = build_n8n_workflow_request,
                    on_done = outcome(target = S.design_scope, assign = save_n8n_reference),
                    on_error = outcome(target = S.design_scope),
                ),
            ),
            S.design_scope: state(
                invoke = invoke_agent(
                    agent = lambda ctx: agent_spec(ctx.designer, id = "catalog_designer", timeout_ms = 600000),
                    prompt = build_design_prompt,
                    tools = [
                        artifact_tool(
                            "submit_design",
                            description = "Submit a concise, verified Starness statechart blueprint",
                            schema = WorkflowDesign,
                            mode = ArtifactMode.replace,
                            required = True,
                        ),
                    ],
                    on_done = outcome(target = S.review_design, assign = save_design),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.review_design: state(
                invoke = invoke_agent(
                    agent = lambda ctx: agent_spec(ctx.design_reviewer, id = "design_reviewer", read_only = True, timeout_ms = 300000),
                    prompt = build_design_review_prompt,
                    tools = [
                        artifact_tool(
                            "submit_design_review",
                            description = "Approve the blueprint or return concrete trim/realism feedback",
                            schema = DesignReview,
                            mode = ArtifactMode.replace,
                            required = True,
                        ),
                    ],
                    on_done = [
                        outcome(target = S.implement_workflow, guard = design_approved),
                        outcome(target = S.design_scope, guard = has_design_attempts, assign = record_design_feedback),
                        outcome(target = S.implement_workflow, assign = record_design_feedback),
                    ],
                    on_error = outcome(target = S.implement_workflow),
                ),
            ),
            S.implement_workflow: state(
                invoke = invoke_agent(
                    agent = build_builder_agent,
                    prompt = build_author_prompt,
                    tools = [
                        artifact_tool(
                            "submit_workflow_files",
                            description = "Report the paths of the authored .star, _test.star, and optional .ui.json files",
                            schema = AuthorReport,
                            mode = ArtifactMode.replace,
                            required = True,
                        ),
                    ],
                    on_done = outcome(target = S.verify_workflow, assign = save_author_report),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.verify_workflow: state(
                invoke = invoke_cmd(
                    cmd = build_verify_cmd,
                    on_done = [
                        outcome(target = S.review_implementation, guard = verify_passed),
                        outcome(target = S.implement_workflow, guard = has_build_attempts, assign = record_verify_failure),
                        outcome(target = S.exhausted, assign = record_verify_failure),
                    ],
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.review_implementation: state(
                invoke = invoke_agent(
                    agent = lambda ctx: agent_spec(ctx.code_reviewer, id = "catalog_reviewer", read_only = True, timeout_ms = 300000),
                    prompt = build_code_review_prompt,
                    tools = [
                        artifact_tool(
                            "submit_code_review",
                            description = "Approve the catalog workflow or return concrete, actionable conciseness/realism feedback",
                            schema = CodeReview,
                            mode = ArtifactMode.replace,
                            required = True,
                        ),
                    ],
                    on_done = [
                        outcome(target = S.done, guard = code_review_approved),
                        outcome(target = S.implement_workflow, guard = has_review_rounds, assign = record_code_review_feedback),
                        outcome(target = S.done, assign = record_code_review_feedback),
                    ],
                    on_error = outcome(target = S.done),
                ),
            ),
            S.done: final_state(output = {"status": "done"}),
            S.exhausted: final_state(output = {"status": "exhausted"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def build_builder_agent(ctx: Ctx):
    if ctx.builder.strip().lower() in ["claude", "claude-code"]:
        return claude_agent(id = "catalog_builder", permission_mode = "bypassPermissions", timeout_ms = 600000)
    return agent_spec(ctx.builder, id = "catalog_builder", timeout_ms = 600000)

def build_load_spec_cmd(ctx: Ctx):
    return exec_spec(cmd = ["cat", ctx.plan_path])

def _extract_loaded_spec(ctx: Ctx, ev: dict):
    plan_raw = str(ev["output"]["stdout"]).strip()
    plan = json.decode(plan_raw) if plan_raw else {}
    for w in plan.get("workflows", []):
        if w.get("slug") == ctx.slug:
            return w
    return None

def spec_missing(ctx: Ctx, ev: dict) -> bool:
    return _extract_loaded_spec(ctx, ev) == None

def save_missing_spec_error(ctx: Ctx, _ev: dict) -> Ctx:
    return update(ctx, error = "slug `" + ctx.slug + "` not found in " + ctx.plan_path)

def has_n8n_id(ctx: Ctx, ev: dict) -> bool:
    spec = _extract_loaded_spec(ctx, ev)
    return spec != None and str(spec.get("n8n_id", "")).strip() != ""

def save_loaded_spec(ctx: Ctx, ev: dict) -> Ctx:
    spec = _extract_loaded_spec(ctx, ev)
    cat = str(spec.get("category", "misc"))
    needs_ui = bool(spec.get("needs_ui_sheet", False))
    nid = str(spec.get("n8n_id", "")).strip()
    return update(
        ctx,
        spec_json = json.encode(spec),
        category = cat,
        n8n_id = nid,
        needs_ui_sheet = needs_ui,
        star_path = "catalog/" + cat + "/" + ctx.slug + ".star",
        test_path = "catalog/" + cat + "/" + ctx.slug + "_test.star",
        ui_path = ("catalog/" + cat + "/" + ctx.slug + ".ui.json") if needs_ui else "",
    )

def build_n8n_workflow_request(ctx: Ctx):
    return http_request(
        method = HttpMethod.GET,
        url = "https://api.n8n.io/templates/workflows/" + ctx.n8n_id,
        timeout_ms = 20000,
    )

def pretty_json_lines(val) -> int:
    t = type(val)
    if t == "dict":
        if len(val) == 0:
            return 1
        total = 2
        for k in val:
            total = total + pretty_json_lines(val[k])
        return total
    if t == "list":
        if len(val) == 0:
            return 1
        total = 2
        for item in val:
            total = total + pretty_json_lines(item)
        return total
    return 1

def effective_max_lines(ctx: Ctx) -> int:
    if ctx.n8n_line_count <= 0:
        return ctx.max_lines
    scaled = int(ctx.n8n_line_count * 1.1)
    if scaled < 120:
        return 120
    if scaled > 320:
        return 320
    return scaled

def save_n8n_reference(ctx: Ctx, ev: dict) -> Ctx:
    out = ev.get("output", {})
    payload = out.get("json") if out.get("json") != None else out.get("body", {})
    if type(payload) != "dict":
        return ctx
    outer_wf = payload.get("workflow", {})
    inner_wf = outer_wf.get("workflow", {}) if type(outer_wf) == "dict" else {}
    if type(inner_wf) != "dict":
        return ctx
    line_count = pretty_json_lines(inner_wf)

    nodes = inner_wf.get("nodes", [])
    node_lines = []
    endpoints = []
    real_count = 0
    for n in nodes:
        if type(n) != "dict":
            continue
        ntype = str(n.get("type", ""))
        if "stickyNote" in ntype:
            continue
        real_count = real_count + 1
        name = str(n.get("name", ""))
        params = n.get("parameters", {})
        url = ""
        method = ""
        if type(params) == "dict":
            if params.get("url") != None:
                url = str(params.get("url"))
            if params.get("method") != None:
                method = str(params.get("method"))
        if url != "":
            ep = (method + " " if method != "" else "") + url
            endpoints.append(name + ": " + ep)
        if len(node_lines) < 35:
            node_lines.append("- " + name + " (" + ntype + ")")

    conns = inner_wf.get("connections", {})
    edge_lines = []
    if type(conns) == "dict":
        for src_name in conns:
            src_obj = conns[src_name]
            if type(src_obj) != "dict":
                continue
            main_list = src_obj.get("main", [])
            if type(main_list) != "list":
                continue
            for branch in main_list:
                if type(branch) != "list":
                    continue
                for target in branch:
                    if type(target) == "dict" and target.get("node") != None and len(edge_lines) < 40:
                        edge_lines.append(str(src_name) + " -> " + str(target.get("node")))

    sections = [
        "n8n template #" + ctx.n8n_id + " (" + str(real_count) + " functional nodes, " + str(line_count) + " lines pretty JSON):",
    ]
    if len(endpoints) > 0:
        sections.append("HTTP endpoints found in n8n template:")
        for ep in endpoints[:15]:
            sections.append("  - " + ep)
    if len(node_lines) > 0:
        sections.append("Functional nodes:")
        sections.extend(node_lines)
    if len(edge_lines) > 0:
        sections.append("Connections:")
        for e in edge_lines:
            sections.append("  - " + e)

    return update(ctx, n8n_node_count = real_count, n8n_line_count = line_count, n8n_reference = "\n".join(sections))

def build_design_prompt(ctx: Ctx) -> str:
    cap = effective_max_lines(ctx)
    fb = ("\n\nDesign reviewer feedback to address:\n" + ctx.design_feedback) if ctx.design_feedback != "" else ""
    ref = ("\n\nn8n reference:\n" + ctx.n8n_reference) if ctx.n8n_reference != "" else ""
    return (
        "Read `skills/starness/SKILL.md` and design a crisp, minimal, production-realistic Starness statechart blueprint "
        + "(read-only planning — do NOT create files yet; call `submit_design` when done).\n\n"
        + "Rules:\n"
        + "- Match the scope and setup footprint of the original n8n workflow—do NOT bolt on extra SaaS integrations "
        + "or Slack/DB audit-logging states (Starness's built-in JSONL/SQLite trace already handles auditing).\n"
        + "- Target 5-10 states and <= " + str(cap) + " lines (scaled from the original n8n workflow).\n"
        + "- Verify real MCP server package names/CLI flags or real public API endpoints—never invent flags.\n"
        + "- Keep `@starness/llm` provider-neutral (`model = field(str, \"gpt-6-luna\")` in `Ctx`, `model = lambda ctx: ctx.model`).\n"
        + "- List anything that must NOT be hand-built (parsers, lexers, protocol boilerplate) in `do_not_build`.\n\n"
        + "Spec:\n" + ctx.spec_json + ref + fb
    )

def save_design(ctx: Ctx, ev: dict) -> Ctx:
    d = artifact(ev, "submit_design", WorkflowDesign)
    rendered = (
        "States (" + str(len(d.states)) + "): " + str(d.states)
        + "\nIntegrations: " + str(d.integrations)
        + "\nSecrets: " + str(d.secrets)
        + "\nEstimated lines: " + str(d.estimated_lines)
        + "\nDo NOT hand-build: " + str(d.do_not_build)
        + "\nSummary: " + d.summary
    )
    return update(ctx, design_summary = rendered, design_attempts = ctx.design_attempts + 1)

def build_design_review_prompt(ctx: Ctx) -> str:
    cap = effective_max_lines(ctx)
    return (
        "You are a ruthless conciseness & realism reviewer for Starness catalog designs (read-only — do NOT edit files; call `submit_design_review`).\n"
        + "Reject (`approved = False`) if: >10 states, estimated_lines > " + str(cap) + ", any fake/example.com integration or invented MCP flag, "
        + "extra SaaS services bolted on beyond the original n8n workflow, hand-rolled parsers/lexers, or unnecessary boilerplate.\n\n"
        + "Proposed design:\n" + ctx.design_summary + "\n\nOriginal spec:\n" + ctx.spec_json
    )

def design_approved(_ctx: Ctx, ev: dict) -> bool:
    return artifact(ev, "submit_design_review", DesignReview).approved

def has_design_attempts(ctx: Ctx, _ev: dict) -> bool:
    return ctx.design_attempts < ctx.max_design_attempts

def record_design_feedback(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, design_feedback = artifact(ev, "submit_design_review", DesignReview).feedback)

def build_author_prompt(ctx: Ctx) -> str:
    n8n_block = (
        "\n\nn8n STRUCTURAL REFERENCE (real endpoints & domain context only):\n" + ctx.n8n_reference
        if ctx.n8n_reference != "" else ""
    )
    feedback_block = (
        "\n\nPREVIOUS VERIFICATION / REVIEW FEEDBACK TO FIX:\n" + ctx.last_feedback
        if ctx.last_feedback != "" else ""
    )
    ui_target = "catalog/" + ctx.category + "/" + ctx.slug + ".ui.json"
    cap = effective_max_lines(ctx)
    return (
        "Read `skills/starness/SKILL.md` and `skills/starness/references/modules.md`, then implement this "
        + "Starness catalog workflow following the approved concise design.\n\n"
        + "VERBATIM SPEC:\n" + ctx.spec_json + "\n\n"
        + "APPROVED CONCISE DESIGN:\n" + ctx.design_summary
        + n8n_block + "\n\n"
        + "Deliverables:\n"
        + "1. `" + ctx.star_path + "` — crisp, idiomatic `.star` statechart (**HARD CAP " + str(cap) + " lines**, scaled from original n8n workflow size).\n"
        + "2. `" + ctx.test_path + "` — `@starness/test` offline suite (4-6 focused scenarios covering happy path, gate/HITL, and error).\n"
        + "3. `" + ui_target + "` — **REQUIRED whenever the workflow has any interactive/human-in-the-loop state** (chat, clarification, approval): clean json-render UI view-sheet for wait/working/failed states (keep it minimal—no clutter header cards).\n\n"
        + "Hard rules:\n"
        + "- KEEP IT CONCISE: The verification gate FAILS if `" + ctx.star_path + "` exceeds " + str(cap) + " lines. Never hand-write SQL parsers, lexers, or verbose boilerplate in Starlark—lean on MCP server native flags, `@starness/decide`, and structured LLM schemas.\n"
        + "- CONFIGURABLE MODELS & AGENTS: Put defaults in `Ctx` (`model`, `decision_model`, agent names) and pass `model = lambda ctx: ctx.model` to `invoke_llm`, `provider = lambda ctx: ctx.decision_model` to `invoke_decision`, and `agent = lambda ctx: agent_spec(ctx.<role>, read_only = ...)` to `invoke_agent` so callers can swap models/providers/harnesses via `--context`.\n"
        + "- REAL INTEGRATIONS ONLY: Zero `example.com` or invented APIs. Use real public APIs or real MCP servers.\n"
        + "- NEVER MENTION N8N: Never reference `n8n` (or any template ID) in `.star` comments, `.md` docs, `.ui.json`, or `_test.star` files — every workflow must read as a native Starness workflow.\n"
        + "- NO STARNESS USER-AGENT: Never set a `User-Agent` header containing `starness` (workflows are run by end users, not an official Starness bot).\n"
        + "- Always capture `on_error` into `ctx.error` and never place `secret(...)` in `context`.\n"
        + "- Run `./target/debug/starness check` (with `--ui` if HITL) and `test` locally before calling `submit_workflow_files`."
        + feedback_block
    )

def save_author_report(ctx: Ctx, ev: dict) -> Ctx:
    rep = artifact(ev, "submit_workflow_files", AuthorReport)
    return update(
        ctx,
        star_path = rep.star_path if rep.star_path != "" else ctx.star_path,
        test_path = rep.test_path if rep.test_path != "" else ctx.test_path,
        ui_path = rep.ui_path,
    )

def build_verify_cmd(ctx: Ctx):
    default_ui = "catalog/" + ctx.category + "/" + ctx.slug + ".ui.json"
    ui_candidate = ctx.ui_path if ctx.ui_path != "" else default_ui
    cap = effective_max_lines(ctx)
    cmd_str = (
        "set -e; "
        + "if grep -qi 'example\\.com' " + ctx.star_path + "; then "
        + "echo 'ERROR: placeholder example.com URL found in " + ctx.star_path + "' >&2; exit 1; fi; "
        + "if grep -qi 'n8n' " + ctx.star_path + "; then "
        + "echo 'ERROR: n8n reference found in " + ctx.star_path + " (never reference n8n in catalog workflows or docs)' >&2; exit 1; fi; "
        + "if grep -qiE 'user-agent.*starness|starness-[a-z0-9_-]+/' " + ctx.star_path + "; then "
        + "echo 'ERROR: starness User-Agent found in " + ctx.star_path + "' >&2; exit 1; fi; "
        + "LINES=$(wc -l < " + ctx.star_path + " | tr -d ' '); "
        + "if [ \"$LINES\" -gt " + str(cap) + " ]; then "
        + "echo \"ERROR: " + ctx.star_path + " is $LINES lines (hard cap " + str(cap) + "). Trim boilerplate and hand-rolled parsers.\" >&2; exit 1; fi; "
        + "INSPECT=$(./target/debug/starness inspect --json --no-diagram " + ctx.star_path + "); "
        + "IS_HITL=$(printf '%s' \"$INSPECT\" | python3 -c 'import json,sys; print(\"true\" if json.load(sys.stdin).get(\"has_human_in_the_loop\") else \"false\")'); "
        + "UI_FLAG=''; "
        + "if [ -f " + ui_candidate + " ]; then UI_FLAG='--ui " + ui_candidate + "'; "
        + "elif [ \"$IS_HITL\" = 'true' ]; then echo 'ERROR: workflow has human-in-the-loop states but missing " + ui_candidate + "' >&2; exit 1; fi; "
        + "./target/debug/starness check " + ctx.star_path + " " + ctx.test_path + " $UI_FLAG; "
        + "./target/debug/starness test " + ctx.test_path
    )
    return exec_spec(cmd = ["sh", "-c", cmd_str], check = False)

def verify_passed(_ctx: Ctx, ev: dict) -> bool:
    return int(ev["output"]["code"]) == 0

def has_build_attempts(ctx: Ctx, _ev: dict) -> bool:
    return ctx.build_attempts + 1 < ctx.max_build_attempts

def record_verify_failure(ctx: Ctx, ev: dict) -> Ctx:
    out = ev["output"]
    msg = str(out["stderr"]) if str(out["stderr"]) != "" else str(out["stdout"])
    return update(ctx, build_attempts = ctx.build_attempts + 1, last_feedback = msg)

def build_code_review_prompt(ctx: Ctx) -> str:
    return (
        "Review `" + ctx.star_path + "` and `" + ctx.test_path + "` (read-only — do not edit files) "
        + "for a developer-facing Starness workflow catalog.\n"
        + "Check: (1) Can a developer read the entire `.star` file in 60 seconds without unnecessary boilerplate or hand-rolled parsers? "
        + "(2) Are the MCP servers / APIs real and runnable out of the box? "
        + "(3) Do the `@starness/test` scenarios cover the core paths cleanly?\n"
        + "Call `submit_code_review` with `approved = True` if it meets catalog quality, or `approved = False` with concrete trim/fix feedback."
    )

def code_review_approved(_ctx: Ctx, ev: dict) -> bool:
    return artifact(ev, "submit_code_review", CodeReview).approved

def has_review_rounds(ctx: Ctx, _ev: dict) -> bool:
    return ctx.review_rounds + 1 < ctx.max_review_rounds

def record_code_review_feedback(ctx: Ctx, ev: dict) -> Ctx:
    fb = artifact(ev, "submit_code_review", CodeReview).feedback
    return update(ctx, review_rounds = ctx.review_rounds + 1, last_feedback = "Code reviewer feedback:\n" + fb)

def save_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "Catalog author failed")))

chart: StateChart = build_chart()
