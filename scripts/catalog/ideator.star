# Stage 1: n8n-Inspired Catalog Ideator (`scripts/catalog/ideator.star`)
#
# Paginates n8n's unfiltered public template search API
# (`https://api.n8n.io/templates/search`), ranks candidates by `totalViews`,
# and curates `target_count` diverse, production-realistic Starness workflow
# specs into `catalog/plan.json` for Stage 2 (`scripts/catalog/author.star`).
#
# (Multi-agent ACP meta-harnesses — e.g. Greptile/CodeRabbit replacement and
# Builder/Verifier/Council patterns — are authored as a separate track rather
# than mixed into n8n template mining.)

load("@starness/exec", "exec_spec", "invoke_cmd")
load("@starness/http", "HttpMethod", "http_request")
load("@starness/llm", "invoke_llm", "llm_structured")

WorkflowSpec = record(
    slug = str,
    category = str,
    title = str,
    n8n_id = str,
    n8n_name = str,
    n8n_views = int,
    problem = str,
    real_integrations = list[str],
    starness_pattern = str,
    needs_ui_sheet = bool,
    key_scenarios = list[str],
)

CatalogPlan = record(
    workflows = list[WorkflowSpec],
)

Ctx = record(
    target_count = field(int, 10),
    pages = field(int, 3),
    rows_per_page = field(int, 30),
    min_views = field(int, 1000),
    top_candidates = field(int, 45),
    model = field(str, "gpt-6-luna"),
    output_path = field(str, "catalog/plan.json"),
    existing_slugs = field(list[str], []),
    n8n_candidates = field(list[dict], []),
    plan_workflows = field(list[dict], []),
    error = field(str, ""),
)

S = state_space(
    "fetch_n8n_templates",
    "curate_specs",
    "write_plan",
    "done",
    "failed",
)

SYSTEM_PROMPT = """You are curating a catalog of runnable `.star` statechart workflows for Starness, inspired by the most-viewed community workflows on n8n.

Hard quality rules:
1. GROUNDED IN POPULAR REAL-WORLD USE CASES: Every spec must be cleanly re-imagined from one of the top-viewed templates provided (include its `n8n_id`, `n8n_name`, and `n8n_views` as internal provenance only). NEVER pick n8n-specific or meta workflows (e.g., backing up n8n workflows, managing n8n instances, "Learn n8n Expressions", n8n REST API automations) or trivial SaaS-to-SaaS OAuth CRUD glue ("watch Google Sheets -> upsert HubSpot"). NEVER mention "n8n" in `slug`, `title`, `problem`, `real_integrations`, or `starness_pattern`.
2. MATCH ORIGINAL SCOPE & LOW FRICTION: Keep the same core scope and integrations as the original popular n8n workflow—it is popular because it is approachable. Do NOT bolt on extra SaaS services (e.g. Slack audit channels, extra databases) that weren't in the original workflow just to force a `parallel_state` or logging; Starness's built-in JSONL/SQLite tracing already provides lossless audit logs automatically.
3. REAL INTEGRATIONS ONLY: Never invent `api.example.com` or fake webhooks. Use real public/open APIs (Bluesky ATProto, GitHub, Slack, ArXiv, Hacker News, Telegram, YouTube, etc.) or real MCP servers (Linear `https://mcp.linear.app/mcp`, Intercom, Zendesk, Stripe, Notion, GitHub, Postgres, Supabase) or local `@starness/exec`.
4. STRICT VARIANCE: Every workflow in `workflows` must solve a meaningfully different real-world problem with a distinct control-flow shape (`parallel_state`, `compound_state`, `@starness/decide` confidence gates, `invoke_all` fan-out, HITL `*.ui.json` approvals, durable retries). Never emit near-duplicates.
5. REALISTIC TRIGGERS & QUEUES: Never hardcode fake single IDs when the real workflow pulls from a live queue, inbox, feed, or repo.
6. NATURAL CATEGORIES: Assign a concise lowercase `category` slug that fits each workflow (e.g., `devops`, `support`, `research`, `content`, `ops`, `data`) and ensure broad spread across the batch.
"""

def build_chart() -> StateChart:
    return statechart(
        id = "catalog_ideator",
        initial = S.fetch_n8n_templates,
        context = Ctx(),
        states = {
            S.fetch_n8n_templates: state(
                invoke = invoke_all(
                    id = "n8n_template_pages",
                    items = build_n8n_requests,
                    max_concurrency = 4,
                    on_done = outcome(target = S.curate_specs, assign = save_n8n_candidates),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.curate_specs: state(
                invoke = invoke_llm(
                    model = lambda ctx: ctx.model,
                    system = SYSTEM_PROMPT,
                    prompt = build_curation_prompt,
                    schema = CatalogPlan,
                    on_done = outcome(target = S.write_plan, assign = save_plan),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.write_plan: state(
                invoke = invoke_cmd(
                    cmd = build_write_plan_cmd,
                    on_done = outcome(target = S.done),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.done: final_state(output = {"status": "done"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def build_n8n_requests(ctx: Ctx) -> list[dict]:
    return [
        batch_item(
            id = "n8n_page_" + str(page),
            kind = "http",
            spec = http_request(
                method = HttpMethod.GET,
                url = "https://api.n8n.io/templates/search?sort=views:desc&rows=" + str(ctx.rows_per_page) + "&page=" + str(page),
                timeout_ms = 20000,
            ),
        )
        for page in range(1, ctx.pages + 1)
    ]

def save_n8n_candidates(ctx: Ctx, ev: dict) -> Ctx:
    results = ev["output"].get("results", [])
    seen = {}
    candidates = []
    for item in results:
        if not item.get("ok", False):
            continue
        out = item.get("output", {})
        payload = out.get("json") if out.get("json") != None else out.get("body", {})
        if type(payload) != "dict":
            continue
        for wf in payload.get("workflows", []):
            wf_id = str(wf.get("id", ""))
            views = int(wf.get("totalViews", 0))
            if wf_id == "" or wf_id in seen or views < ctx.min_views:
                continue
            seen[wf_id] = True
            node_names = []
            for n in wf.get("nodes", [])[:6]:
                if type(n) == "dict" and n.get("displayName", "") != "":
                    node_names.append(str(n.get("displayName", "")))
            desc = str(wf.get("description", ""))
            if len(desc) > 180:
                desc = desc[:180] + "..."
            candidates.append({
                "id": wf_id,
                "name": str(wf.get("name", "")),
                "views": views,
                "nodes": node_names,
                "description": desc,
            })
    ranked = sorted(candidates, key = lambda c: c["views"], reverse = True)[:ctx.top_candidates]
    return update(ctx, n8n_candidates = ranked)

def build_curation_prompt(ctx: Ctx) -> str:
    lines = [
        "Select and design exactly " + str(ctx.target_count) + " distinct, production-realistic Starness workflow specs from the top-viewed n8n templates below.",
        "Avoid any slug already in existing_slugs: " + str(ctx.existing_slugs),
        "",
        "Top-viewed n8n templates fetched live from api.n8n.io/templates/search:",
    ]
    for c in ctx.n8n_candidates:
        lines.append(
            "- [n8n #" + str(c["id"]) + ", " + str(c["views"]) + " views] "
            + str(c["name"]) + " | nodes: " + str(c["nodes"]) + " | " + str(c["description"])
        )
    return "\n".join(lines)

def save_plan(ctx: Ctx, ev: dict) -> Ctx:
    plan = llm_structured(ev, CatalogPlan)
    serialized = []
    for w in plan.workflows:
        serialized.append({
            "slug": w.slug,
            "category": w.category,
            "title": w.title,
            "n8n_id": w.n8n_id,
            "n8n_name": w.n8n_name,
            "n8n_views": w.n8n_views,
            "problem": w.problem,
            "real_integrations": w.real_integrations,
            "starness_pattern": w.starness_pattern,
            "needs_ui_sheet": w.needs_ui_sheet,
            "key_scenarios": w.key_scenarios,
        })
    return update(ctx, plan_workflows = serialized)

def build_write_plan_cmd(ctx: Ctx):
    script = (
        "import ast, json, os, sys; "
        + "path = sys.argv[1]; "
        + "os.makedirs(os.path.dirname(path) or '.', exist_ok=True); "
        + "data = ast.literal_eval(sys.stdin.read()); "
        + "open(path, 'w').write(json.dumps(data, indent=2) + '\\n'); "
        + "print(f'Wrote {len(data[\"workflows\"])} workflow specs to {path}')"
    )
    return exec_spec(
        cmd = ["python3", "-c", script, ctx.output_path],
        stdin = repr({"workflows": ctx.plan_workflows}),
    )

def save_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "Catalog ideator failed")))

chart: StateChart = build_chart()
