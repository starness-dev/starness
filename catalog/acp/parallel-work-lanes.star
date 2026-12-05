# Split Coding Work into Parallel Lanes — one architect, three concurrent workers, one integrator.
#
# planning (Antigravity) -> executing_lanes (3 x Claude Code in parallel, disjoint file ownership)
#   -> verifying_tests (`test_cmd`) -> integrating (read-only Codex) -> completed | needs_rework | failed
#
# Prerequisites (no secrets are read by this workflow; each CLI uses its own login):
#   - Antigravity `agy` CLI with ACP support (`agy acp`), signed in
#   - Claude Code `claude` CLI and OpenAI Codex `codex` CLI, installed and signed in
#
# Run from the root of the TARGET repository (agents and `test_cmd` use the current working directory),
# pointing at this workflow by absolute path:
#
#   cd ~/src/my-app && starness run /path/to/starchart/catalog/acp/parallel-work-lanes.star --trace - \
#     --context '{"task": "Add pagination to the users API, client, and CLI", "test_cmd": "cargo test --workspace"}'

load("@starness/acp", "ArtifactMode", "agent_spec", "artifact", "artifact_tool", "invoke_agent")
load("@starness/exec", "exec_spec", "invoke_cmd")

LaneStatus = enum("DONE", "BLOCKED", "ERROR")

LaneSpec = record(name = str, files = list[str], instructions = str)
LanePlan = record(lanes = list[LaneSpec], interfaces = field(str, ""))
LaneResult = record(status = LaneStatus, summary = str, files_changed = list[str], blockers = field(list[str], []))
IntegrationIssue = record(lanes = list[str], file = str, detail = str, fix = str)
IntegrationVerdict = record(approved = bool, summary = str, issues = field(list[IntegrationIssue], []))

Ctx = record(
    task = field(str, ""),
    test_cmd = field(str, ""),  # optional workspace test command (e.g. "npm test", "pytest", "cargo test"); leave empty to skip shell step
    architect = field(str, "agy"),
    worker = field(str, "claude"),
    integrator = field(str, "codex"),
    lanes = field(list[LaneSpec], []),
    interfaces = field(str, ""),
    lane_results = field(dict[str, LaneResult], {}),
    blockers = field(list[str], []),
    test_exit_code = field(int, 0),
    test_output = field(str, ""),
    integration_summary = field(str, ""),
    integration_issues = field(list[IntegrationIssue], []),
    error = field(str, ""),
)

S = state_space("planning", "executing_lanes", "verifying_tests", "integrating", "completed", "needs_rework", "failed")

LANES = ["lane_1", "lane_2", "lane_3"]
MAX_TEXT = 20000

ARCHITECT_PROMPT = """You are the architect. Split the task in <context> into exactly 3 lanes that can be implemented
concurrently by independent engineers. Each lane owns a NON-EMPTY list of files, spelled canonically relative to the
repo root (`src/a.rs`, never `./src/a.rs` or absolute paths); no file may appear in two lanes. Write each lane's
`instructions` so they are complete on their own (the worker sees only its lane), and describe any shared
types/signatures the lanes must agree on in `interfaces`. Do not edit files. Call `submit_lane_plan` exactly once."""

WORKER_PROMPT = """You are one of 3 engineers working in parallel on the same repository. Follow the lane instructions
below verbatim. Edit ONLY your owned files; other lanes own every other file. Honor the shared interfaces exactly.
If you cannot finish without editing a file you do not own, stop and report status BLOCKED with concrete `blockers`.
Report `files_changed` using the owned paths exactly as spelled. Call `submit_lane_result` exactly once.

Owned files: %s
Shared interfaces: %s

Lane instructions:
%s"""

INTEGRATOR_PROMPT = """You are the integrator. Three engineers implemented the lanes in <context> in parallel, and the
workspace tests pass. Do not edit files. Audit the cross-lane seams in the working tree: signatures, types, names, wire
formats, and imports that one lane defines and another consumes. Ignore style. Call `submit_integration_verdict` once:
approve only if the lanes fit together; otherwise list each mismatch with the lanes involved and an actionable fix."""

def build_chart() -> StateChart:
    return statechart(
        id = "parallel_work_lanes",
        initial = S.planning,
        context = Ctx(),
        states = {
            S.planning: state(invoke = invoke_agent(
                id = "architect",
                agent = lambda ctx: agent_spec(ctx.architect, id = "architect", read_only = True),
                prompt = ARCHITECT_PROMPT,
                context = lambda ctx: {"task": ctx.task, "test_command": ctx.test_cmd},
                tools = [artifact_tool("submit_lane_plan", description = "Submit the 3-lane work plan.", schema = LanePlan,
                                       mode = ArtifactMode.once, required = True, validate = validate_disjoint_lanes)],
                on_done = outcome(target = S.executing_lanes, assign = save_plan),
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.executing_lanes: parallel_state(
                branches = {name: lane_worker(i, name) for i, name in enumerate(LANES)},
                on_done = [
                    outcome(target = S.verifying_tests, guard = lambda ctx, _ev: all_lanes_succeeded(ctx, _ev) and ctx.test_cmd.strip() != ""),
                    outcome(target = S.integrating, guard = all_lanes_succeeded),
                    outcome(target = S.failed, assign = collect_blockers),
                ],
            ),
            S.verifying_tests: state(invoke = invoke_cmd(
                cmd = lambda ctx: exec_spec(cmd = ["sh", "-c", ctx.test_cmd], timeout_ms = 1800000, check = False),
                on_done = [
                    outcome(target = S.integrating, guard = tests_passed, assign = save_tests),
                    outcome(target = S.failed, assign = fail_tests),
                ],
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.integrating: state(invoke = invoke_agent(
                id = "integrator",
                agent = lambda ctx: agent_spec(ctx.integrator, id = "integrator", read_only = True),
                prompt = INTEGRATOR_PROMPT,
                context = lambda ctx: {
                    "task": ctx.task,
                    "interfaces": ctx.interfaces,
                    "lanes": [{"name": l.name, "files": l.files, "result": ctx.lane_results.get(n)} for n, l in zip(LANES, ctx.lanes)],
                },
                tools = [artifact_tool("submit_integration_verdict", description = "Submit the integration verdict.", schema = IntegrationVerdict,
                                       mode = ArtifactMode.once, required = True, validate = require_issues_on_reject)],
                on_done = [
                    outcome(target = S.completed, guard = approved, assign = save_verdict),
                    outcome(target = S.needs_rework, assign = save_verdict),
                ],
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.completed: final_state(output = {"status": "completed"}),
            S.needs_rework: final_state(output = {"status": "needs_rework"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def lane_worker(index: int, name: str):
    def save(ctx: Ctx, result: LaneResult) -> Ctx:
        return update(ctx, lane_results = dict(ctx.lane_results, **{name: result}))

    def save_result(ctx: Ctx, ev: dict) -> Ctx:
        return save(ctx, artifact(ev, "submit_lane_result", LaneResult))

    def save_crash(ctx: Ctx, ev: dict) -> Ctx:
        err = str(ev.get("error", "unknown error")).split("\n")[0]
        return save(ctx, LaneResult(status = LaneStatus.ERROR, summary = "", files_changed = [], blockers = [err]))

    # Checks the worker's self-reported edits against its owned paths (string equality on canonical paths).
    # This validates the report; it is not filesystem isolation — the integrator and tests audit the real tree.
    def check_report(ctx: Ctx, r: LaneResult) -> str | None:
        stray = [f for f in r.files_changed if f not in ctx.lanes[index].files]
        if stray:
            return "Reported edits outside this lane: " + ", ".join(stray)
        if r.status != LaneStatus.DONE and not r.blockers:
            return "A %s result must list at least one blocker." % r.status.value
        return None

    return invoke_agent(
        id = name,
        agent = lambda ctx: agent_spec(ctx.worker, id = name),
        prompt = lambda ctx: WORKER_PROMPT % (", ".join(ctx.lanes[index].files), ctx.interfaces or "(none)", ctx.lanes[index].instructions),
        tools = [artifact_tool("submit_lane_result", description = "Submit this lane's result.", schema = LaneResult,
                               mode = ArtifactMode.once, required = True, validate = check_report)],
        on_done = outcome(assign = save_result),
        on_error = outcome(assign = save_crash),
    )

def validate_disjoint_lanes(_ctx: Ctx, plan: LanePlan) -> str | None:
    if len(plan.lanes) != len(LANES):
        return "The plan must have exactly %d lanes, got %d." % (len(LANES), len(plan.lanes))
    owner = {}
    for lane in plan.lanes:
        if not lane.name.strip() or not lane.files or not lane.instructions.strip():
            return "Lane `%s` needs a name, at least one file, and non-empty instructions." % lane.name
        for f in lane.files:
            # Canonical repo-relative spelling only, so `x.rs` and `./x.rs` cannot both be "owned".
            if any([seg in ["", ".", ".."] for seg in f.split("/")]):
                return "File `%s` must be a canonical repo-relative path (no leading `/`, `.` or `..` segments)." % f
            if f in owner:
                return "File `%s` is in both `%s` and `%s`; lanes must be disjoint." % (f, owner[f], lane.name)
            owner[f] = lane.name
    return None

def require_issues_on_reject(_ctx: Ctx, v: IntegrationVerdict) -> str | None:
    return "A rejection must list at least one integration issue." if not v.approved and not v.issues else None

def save_plan(ctx: Ctx, ev: dict) -> Ctx:
    plan = artifact(ev, "submit_lane_plan", LanePlan)
    return update(ctx, lanes = plan.lanes, interfaces = plan.interfaces)

def all_lanes_succeeded(ctx: Ctx, _ev: dict) -> bool:
    return all([n in ctx.lane_results and ctx.lane_results[n].status == LaneStatus.DONE for n in LANES])

def collect_blockers(ctx: Ctx, _ev: dict) -> Ctx:
    failed = [(n, ctx.lane_results[n]) for n in LANES if n in ctx.lane_results and ctx.lane_results[n].status != LaneStatus.DONE]
    blockers = ["%s (%s): %s" % (n, r.status.value, b) for n, r in failed for b in r.blockers]
    return update(ctx, blockers = blockers, error = "%d lane(s) did not complete." % len(failed))

def tests_passed(_ctx: Ctx, ev: dict) -> bool:
    return ev["output"]["code"] == 0

def save_tests(ctx: Ctx, ev: dict) -> Ctx:
    out = ev["output"]
    return update(ctx, test_exit_code = out["code"], test_output = (out["stdout"] + "\n" + out["stderr"]).strip()[-MAX_TEXT:])

def fail_tests(ctx: Ctx, ev: dict) -> Ctx:
    return update(save_tests(ctx, ev), error = "`%s` exited with code %d." % (ctx.test_cmd, ev["output"]["code"]))

def approved(_ctx: Ctx, ev: dict) -> bool:
    return artifact(ev, "submit_integration_verdict", IntegrationVerdict).approved

def save_verdict(ctx: Ctx, ev: dict) -> Ctx:
    v = artifact(ev, "submit_integration_verdict", IntegrationVerdict)
    return update(ctx, integration_summary = v.summary, integration_issues = v.issues)

def capture_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "unknown error")))

chart: StateChart = build_chart()
