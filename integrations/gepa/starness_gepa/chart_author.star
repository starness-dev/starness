# Self-checking Starness Chart Authoring Agent (`drafting` -> `checking` <-> `repairing` -> `done`).
#
# Given an English authoring request or GEPA reflection prompt + `skills/starness/SKILL.md`:
#   1. `drafting`: generates a complete `.star` statechart.
#   2. `checking`: writes the draft to `work_dir/chart_name` and runs `starness check`
#      (and `starness test` when `test_name` is provided).
#   3. `repairing`: feeds exact `starness check` / `starness test` diagnostics back to
#      the LLM (up to `max_repairs` times) until the chart passes static typechecking
#      and offline unit tests cleanly.

load("@starness/exec", "exec_result", "invoke_cmd")
load(
    "@starness/llm",
    "LlmMessage",
    "assistant_msg",
    "invoke_llm",
    "llm_text",
    "user_msg",
)

AUTHOR_SYSTEM_PROMPT = """You are an expert Starness (`.star` Starlark 0.14 statechart) engineer.
Your job is to output a complete, valid, statically typechecked `.star` statechart file.

Rules:
- Output ONLY the complete `.star` source code inside a single ```starlark ... ``` fenced block (no prose before or after).
- Preserve all required exports (`S = state_space(...)`, `chart: StateChart = build_chart()`, and any enums/symbols imported by the test suite).
- Follow Starness 0.14 Starlark typing rules strictly (`record(...)`, `field(T, default)`, `enum(...)`, `state_space(...)`, `outcome(...)`, `transition(...)`, `update(ctx, ...)`).
- Never output English prose instead of `.star` code."""

AuthorCtx = record(
    model = field(str, "gpt-5.4"),
    starness_bin = field(str, "starness"),
    skill_doc = field(str, ""),
    work_dir = field(str, "."),
    chart_name = field(str, "chart.star"),
    test_name = field(str, ""),
    prompt = field(str, ""),
    max_repairs = field(int, 3),
    attempt = field(int, 0),
    messages = field(list[LlmMessage], []),
    draft_source = field(str, ""),
    check_error = field(str, ""),
    verified = field(bool, False),
)

S = state_space(
    "drafting",
    "checking",
    "repairing",
    "done",
    "failed",
)

def build_chart() -> StateChart:
    return statechart(
        id = "starness_chart_author",
        description = "Self-checking Starness chart authoring agent: drafts .star source with SKILL.md, validates with `starness check` + `starness test`, and repairs diagnostics automatically.",
        initial = S.drafting,
        context = AuthorCtx(),
        states = {
            S.drafting: state(
                invoke = invoke_llm(
                    id = "draft_chart",
                    model = lambda ctx: ctx.model,
                    system = build_system_prompt,
                    messages = build_initial_messages,
                    on_done = outcome(target = S.checking, assign = save_initial_draft),
                    on_error = outcome(target = S.failed, assign = save_llm_error),
                ),
            ),
            S.checking: state(
                invoke = invoke_cmd(
                    id = "check_and_test_chart",
                    cmd = build_check_cmd,
                    on_done = outcome(target = S.done, assign = mark_verified),
                    on_error = [
                        outcome(
                            target = S.repairing,
                            guard = can_repair,
                            assign = save_check_failure,
                        ),
                        outcome(
                            target = S.failed,
                            assign = save_check_failure,
                        ),
                    ],
                ),
            ),
            S.repairing: state(
                invoke = invoke_llm(
                    id = "repair_chart",
                    model = lambda ctx: ctx.model,
                    system = build_system_prompt,
                    messages = build_repair_messages,
                    on_done = outcome(target = S.checking, assign = save_repair_draft),
                    on_error = outcome(target = S.failed, assign = save_llm_error),
                ),
            ),
            S.done: final_state(output = {"status": "verified"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

# ── Pure Helpers, Guards & Reducers ──────────────────────────────────────────

def build_system_prompt(ctx: AuthorCtx) -> str:
    if len(ctx.skill_doc) > 0:
        return AUTHOR_SYSTEM_PROMPT + "\n\n## Starness DSL Reference (`SKILL.md`)\n" + ctx.skill_doc
    return AUTHOR_SYSTEM_PROMPT

def build_initial_messages(ctx: AuthorCtx) -> list[LlmMessage]:
    return [user_msg(ctx.prompt)]

def build_repair_messages(ctx: AuthorCtx) -> list[LlmMessage]:
    return ctx.messages

def _strip_code_fence(raw: str) -> str:
    text = raw.strip()
    if "```" not in text:
        return text
    parts = text.split("```")
    if len(parts) < 3:
        return text
    block = parts[1]
    lines = block.split("\n")
    if len(lines) > 0:
        first = lines[0].strip().lower()
        if first in ["starlark", "python", "py", "star", ""]:
            return "\n".join(lines[1:]).strip()
    return block.strip()

def save_initial_draft(ctx: AuthorCtx, ev: dict) -> AuthorCtx:
    src = _strip_code_fence(llm_text(ev))
    return update(
        ctx,
        attempt = 1,
        draft_source = src,
        messages = [user_msg(ctx.prompt), assistant_msg(ev)],
    )

def save_repair_draft(ctx: AuthorCtx, ev: dict) -> AuthorCtx:
    src = _strip_code_fence(llm_text(ev))
    return update(
        ctx,
        attempt = ctx.attempt + 1,
        draft_source = src,
        messages = ctx.messages + [assistant_msg(ev)],
    )

def build_check_cmd(ctx: AuthorCtx) -> list[str]:
    # Pass source and paths via argv (zero shell-quoting issues) to write the draft
    # into work_dir and run `starness check` (+ `starness test` if test_name is set).
    script = """
set -euo pipefail
WORK_DIR="$1"
CHART_PATH="$WORK_DIR/$2"
TEST_NAME="$3"
STARNESS_BIN="$4"
SOURCE_TEXT="$5"

mkdir -p "$WORK_DIR"
printf '%s\n' "$SOURCE_TEXT" > "$CHART_PATH"

if [ -n "$TEST_NAME" ] && [ -f "$WORK_DIR/$TEST_NAME" ]; then
  "$STARNESS_BIN" check "$CHART_PATH" "$WORK_DIR/$TEST_NAME"
  "$STARNESS_BIN" test "$WORK_DIR/$TEST_NAME"
else
  "$STARNESS_BIN" check "$CHART_PATH"
fi
"""
    return [
        "bash",
        "-c",
        script,
        "--",
        ctx.work_dir,
        ctx.chart_name,
        ctx.test_name,
        ctx.starness_bin,
        ctx.draft_source,
    ]

def can_repair(ctx: AuthorCtx, _ev: dict) -> bool:
    return ctx.attempt <= ctx.max_repairs

def mark_verified(ctx: AuthorCtx, _ev: dict) -> AuthorCtx:
    return update(ctx, verified = True, check_error = "")

def save_check_failure(ctx: AuthorCtx, ev: dict) -> AuthorCtx:
    diag = str(ev.get("error", "")).strip()
    if len(diag) == 0:
        res = exec_result(ev)
        diag = (res.stdout + "\n" + res.stderr).strip()
    if len(diag) > 3500:
        diag = diag[:3500] + "\n...[truncated]..."
    repair_prompt = (
        "Your `.star` draft failed `starness check` / `starness test` (attempt " + str(ctx.attempt) + "):\n\n" +
        diag +
        "\n\nFix every error above and return ONLY the complete corrected `.star` file inside ```starlark ... ```."
    )
    return update(
        ctx,
        verified = False,
        check_error = diag,
        messages = ctx.messages + [user_msg(repair_prompt)],
    )

def save_llm_error(ctx: AuthorCtx, ev: dict) -> AuthorCtx:
    return update(ctx, verified = False, check_error = str(ev.get("error", "unknown error")))

chart: StateChart = build_chart()
