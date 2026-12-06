# 06 — Headless Coding Harness for Harbor Sandboxed Evals
#
# A single-file, non-interactive coding agent designed for containerized Harbor
# evaluations (custom Harbor task directories or public Harbor datasets):
# - Accepts `--context '{"instruction": "...", "model": "..."}'` directly (no UI/stdin required).
# - Exposes `system_prompt` in `Ctx` so prompts can be A/B tested or evolved via GEPA.
# - Runs parallel `bash` tool calls via `invoke_all` with truncated output protection.
# - Uses declarative `budget(...)` to wrap up cleanly at 80% spend and stop at 100%.
#
# Run locally:
#   starness run examples/06_harbor_coding_harness.star \
#     --context '{"instruction":"List files in the current directory and summarize them."}' \
#     --atif trajectory.json
#
# Run inside Harbor sandboxes:
#   harbor run -p ./evals/harbor_tasks \
#     -a starness_harbor:StarnessInstalledAgent \
#     --ak chart=examples/06_harbor_coding_harness.star \
#     --ak max_cost_usd=1.50 -m openai/gpt-5.4-mini -e docker

load("@starness/exec", "exec_result", "exec_spec")
load(
    "@starness/llm",
    "LlmMessage",
    "ToolCall",
    "assistant_msg",
    "has_tool_calls",
    "invoke_llm",
    "llm_text",
    "llm_tool_calls",
    "tool_def",
    "tool_result",
    "user_msg",
)

BashArgs = record(
    command = str,
)

DEFAULT_SYSTEM_PROMPT = """You are an autonomous terminal coding agent solving a task inside a Linux container.
Use the `bash` tool to inspect the environment, edit files, and run tests to verify your solution.
When the task is complete and verified, reply concisely with a summary of what you did and stop calling tools."""

MAX_OUTPUT_CHARS = 8000

HarborCtx = record(
    instruction = field(str, ""),
    model = field(str, "claude-sonnet-4-6"),
    system_prompt = field(str, DEFAULT_SYSTEM_PROMPT),
    docker_container = field(str, ""),
    max_turns = field(int, 30),
    turn = field(int, 0),
    messages = field(list[LlmMessage], []),
    pending_calls = field(list[ToolCall], []),
    summary = field(str, ""),
    budget_warning = field(bool, False),
    error = field(str, ""),
)

S = state_space("thinking", "acting", "wrapping_up", "done", "failed")

BASH_TOOL = tool_def(
    name = "bash",
    description = "Execute a shell command via `sh -lc` in the container working directory.",
    schema = BashArgs,
)

def build_chart() -> StateChart:
    return statechart(
        id = "harbor_coding_harness",
        description = "Headless autonomous coding harness with invoke_all bash tool loop and budget guardrails for Harbor sandboxed evals.",
        initial = S.thinking,
        context = HarborCtx(),
        budget = budget(
            max_cost_usd = 2.00,
            warn_at_ratio = 0.8,
            on_exceeded = "event",
        ),
        states = {
            S.thinking: state(
                invoke = invoke_llm(
                    id = "agent_turn",
                    model = lambda ctx: ctx.model,
                    system = lambda ctx: ctx.system_prompt,
                    messages = build_messages,
                    tools = [BASH_TOOL],
                    on_done = [
                        outcome(
                            target = S.acting,
                            guard = should_run_tools,
                            assign = record_tool_turn,
                        ),
                        outcome(
                            target = S.done,
                            assign = record_final_answer,
                        ),
                    ],
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
                on = [
                    transition(event = "starness.budget.warning", target = S.wrapping_up, assign = mark_budget_warning),
                    transition(event = "starness.budget.exceeded", target = S.done, assign = stop_on_budget),
                ],
            ),
            S.acting: state(
                invoke = invoke_all(
                    id = "run_bash_tools",
                    items = build_bash_batch,
                    max_concurrency = 4,
                    on_done = outcome(target = S.thinking, assign = record_tool_outputs),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
                on = [
                    transition(event = "starness.budget.warning", target = S.wrapping_up, assign = mark_budget_warning),
                    transition(event = "starness.budget.exceeded", target = S.done, assign = stop_on_budget),
                ],
            ),
            S.wrapping_up: state(
                invoke = invoke_llm(
                    id = "wrap_up_turn",
                    model = lambda ctx: ctx.model,
                    system = lambda ctx: ctx.system_prompt,
                    messages = build_wrap_up_messages,
                    on_done = outcome(target = S.done, assign = record_final_answer),
                    on_error = outcome(target = S.done, assign = stop_on_budget),
                ),
                on = [
                    transition(event = "starness.budget.exceeded", target = S.done, assign = stop_on_budget),
                ],
            ),
            S.done: final_state(output = {"status": "done"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def build_messages(ctx: HarborCtx) -> list[LlmMessage]:
    if len(ctx.messages) == 0:
        return [user_msg(ctx.instruction or "Inspect the workspace and report status.")]
    return ctx.messages

def build_wrap_up_messages(ctx: HarborCtx) -> list[LlmMessage]:
    return build_messages(ctx) + [
        user_msg("Budget warning: summarize your completed work and verification concisely without further tool calls."),
    ]

def should_run_tools(ctx: HarborCtx, ev: dict) -> bool:
    return has_tool_calls(ev) and not ctx.budget_warning and ctx.turn < ctx.max_turns

def record_tool_turn(ctx: HarborCtx, ev: dict) -> HarborCtx:
    base = ctx.messages if len(ctx.messages) > 0 else [user_msg(ctx.instruction)]
    return update(
        ctx,
        turn = ctx.turn + 1,
        messages = base + [assistant_msg(ev)],
        pending_calls = llm_tool_calls(ev),
    )

def record_final_answer(ctx: HarborCtx, ev: dict) -> HarborCtx:
    base = ctx.messages if len(ctx.messages) > 0 else [user_msg(ctx.instruction)]
    return update(
        ctx,
        turn = ctx.turn + 1,
        messages = base + [assistant_msg(ev)],
        pending_calls = [],
        summary = llm_text(ev),
    )

def build_bash_batch(ctx: HarborCtx) -> list[dict]:
    items = []
    for call in ctx.pending_calls:
        cmd = str(call.args.get("command", ""))
        exec_argv = (
            ["docker", "exec", ctx.docker_container, "sh", "-lc", cmd]
            if len(ctx.docker_container) > 0
            else ["sh", "-lc", cmd]
        )
        items.append(
            batch_item(
                id = call.id,
                spec = exec_spec(cmd = exec_argv, check = False),
            ),
        )
    return items

def _truncate(text: str) -> str:
    if len(text) <= MAX_OUTPUT_CHARS:
        return text
    return text[:MAX_OUTPUT_CHARS] + "\n...[truncated]..."

def record_tool_outputs(ctx: HarborCtx, ev: dict) -> HarborCtx:
    batch = ev.get("output", {})
    results = batch.get("results", []) if type(batch) == "dict" else []
    by_id = {}
    for item in results:
        if type(item) == "dict" and "id" in item:
            by_id[str(item.get("id", ""))] = item

    tool_msgs = []
    for call in ctx.pending_calls:
        item = by_id.get(call.id, {})
        if item.get("ok", False):
            res = exec_result(item)
            body = "exit_code=" + str(res.code)
            if len(res.stdout) > 0:
                body = body + "\nstdout:\n" + _truncate(res.stdout)
            if len(res.stderr) > 0:
                body = body + "\nstderr:\n" + _truncate(res.stderr)
        else:
            body = "ERROR: " + str(item.get("error", "command failed"))
        tool_msgs.append(tool_result(call, body))

    return update(
        ctx,
        messages = ctx.messages + tool_msgs,
        pending_calls = [],
    )

def mark_budget_warning(ctx: HarborCtx, _ev: dict) -> HarborCtx:
    return update(ctx, budget_warning = True)

def stop_on_budget(ctx: HarborCtx, _ev: dict) -> HarborCtx:
    return update(
        ctx,
        pending_calls = [],
        summary = ctx.summary if len(ctx.summary) > 0 else "Stopped at budget cap.",
    )

def save_error(ctx: HarborCtx, ev: dict) -> HarborCtx:
    return update(ctx, error = str(ev.get("error", "unknown error")))

chart: StateChart = build_chart()
