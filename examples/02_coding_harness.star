# 02 — Coding Harness with `@starness/decide` Permission Gate
#
# Builds on `01_chat_harness.star` by adding:
# - `@starness/exec` (`bash` tool) + `invoke_all` bounded-concurrency parallel tool execution.
# - `@starness/decide` permission classifier inside a `working` compound state:
#     1. `thinking`               — invokes the LLM with the `bash` tool.
#     2. `classifying_permission` — evaluates pending commands with calibrated probabilities
#                                   (`ALLOW` / `ASK_HUMAN` / `DENY` + `destructive` noul check):
#          - High-confidence `ALLOW` (non-destructive) -> runs immediately in `acting`.
#          - High-confidence `DENY` (or destructive)   -> feeds refusal back to `thinking`.
#          - Uncertain, `ASK_HUMAN`, or decide error   -> fail-safe pause in `awaiting_approval`.
#     3. `acting`                 — runs approved commands in parallel via `invoke_all`.
# - `INTERRUPT` / `EXIT` on `working` cancel whichever child invoke (LLM, decide, or bash) is active.
#
# Try it:
#   starness run -i examples/02_coding_harness.star --ui examples/02_coding_harness.ui.json
#   starness serve examples/02_coding_harness.star --ui examples/02_coding_harness.ui.json --bind 127.0.0.1:8080

load(
    "@starness/decide",
    "DecisionProvider",
    "choice",
    "confidence",
    "invoke_decision",
    "is_yes",
    "noul",
    "openai_decision",
    "prob",
    "refused",
    "selected",
)
load("@starness/exec", "exec_result", "exec_spec")
load(
    "@starness/llm",
    "LlmMessage",
    "LlmModel",
    "ToolCall",
    "ToolChoice",
    "assistant_msg",
    "attachments_from",
    "has_tool_calls",
    "invoke_llm",
    "llm_model",
    "llm_tool_calls",
    "tool_def",
    "tool_result",
    "user_msg",
)
load("@starness/secrets", "secret")

# Events dispatched from the UI, CLI, or HTTP API.
HarnessEvent = enum("PROMPT", "APPROVE", "DENY", "INTERRUPT", "EXIT")
PromptPayload = record(text = field(str))
DenyPayload = record(reason = field(str, ""))

# Discrete permission verdicts returned by the `@starness/decide` classifier.
PermAction = enum("ALLOW", "ASK_HUMAN", "DENY")

# Typed JSON Schema for the `bash` tool exposed to the LLM.
BashArgs = record(
    command = str,
)

# Immutable machine context shared across all states and bound by `02_coding_harness.ui.json`.
CodingCtx = record(
    model = field(str, "gpt-6-luna"),
    decision_model = field(str, "gpt-6-luna"),
    llm_endpoint = field(str, ""),
    decision_endpoint = field(str, ""),
    min_auto_prob = field(float, 0.85),
    cwd = field(str, ""),
    messages = field(list[LlmMessage], []),
    pending_calls = field(list[ToolCall], []),
    approval_rows = field(list[list[str]], []),
    last_decision = field(str, ""),
    last_decision_prob = field(float, 0.0),
    tool_runs = field(int, 0),
    tool_errors = field(int, 0),
    error = field(str, ""),
)

# All states in this machine (`thinking`..`acting` live inside the `working` compound state).
S = state_space(
    "gather_input",
    "working",
    "thinking",
    "classifying_permission",
    "awaiting_approval",
    "acting",
    "done",
    "failed",
)

SYSTEM_PROMPT = """You are a careful, concise coding assistant with access to a `bash` tool.
Inspect the repository with read-only commands before proposing edits.
When a command is denied by the permission policy or user, explain why and offer a safer alternative."""

MAX_OUTPUT_CHARS = 8000

# ── Statechart Definition ────────────────────────────────────────────────────
# Wrapped in `build_machine()` so the statechart sits at the top of the file while
# referencing the named guards, reducers, and batch builders defined below.

def build_chart() -> StateChart:
    return statechart(
        id = "coding_harness",
        description = "Multi-turn coding harness with @starness/decide permission gate and invoke_all",
        initial = S.gather_input,
        events = {
            HarnessEvent.PROMPT: PromptPayload,
            HarnessEvent.APPROVE: None,
            HarnessEvent.DENY: DenyPayload,
            HarnessEvent.INTERRUPT: None,
            HarnessEvent.EXIT: None,
        },
        context = CodingCtx(),
        states = {
            # 1. Wait for the user's next prompt (text and/or dragged files) or EXIT.
            S.gather_input: state(
                on = [
                    transition(
                        event = HarnessEvent.PROMPT,
                        guard = is_exit_prompt,
                        target = S.done,
                    ),
                    transition(
                        event = HarnessEvent.PROMPT,
                        guard = has_prompt,
                        target = S.working,
                        assign = append_user_prompt,
                    ),
                    transition(
                        event = HarnessEvent.EXIT,
                        target = S.done,
                    ),
                ],
            ),
            # 2. Active agent loop: parent compound state handles INTERRUPT/EXIT once for all substates.
            S.working: compound_state(
                initial = S.thinking,
                on = [
                    transition(
                        event = HarnessEvent.INTERRUPT,
                        target = S.gather_input,
                        assign = record_interrupt,
                    ),
                    transition(
                        event = HarnessEvent.EXIT,
                        target = S.done,
                    ),
                ],
                states = {
                    # 2a. Stream an LLM turn; if it requests `bash` tool calls, gate them first.
                    S.thinking: state(
                        invoke = invoke_llm(
                            id = "coding_turn",
                            model = select_model,
                            system = SYSTEM_PROMPT,
                            messages = lambda ctx: ctx.messages,
                            tools = [
                                tool_def(
                                    name = "bash",
                                    description = "Execute a shell command in the workspace.",
                                    schema = BashArgs,
                                ),
                            ],
                            tool_choice = ToolChoice.auto,
                            on_done = [
                                outcome(
                                    guard = lambda _ctx, ev: has_tool_calls(ev),
                                    target = S.classifying_permission,
                                    assign = queue_tool_calls,
                                ),
                                outcome(
                                    target = S.gather_input,
                                    assign = record_final_reply,
                                ),
                            ],
                            on_error = outcome(
                                target = S.failed,
                                assign = record_error,
                            ),
                        ),
                    ),
                    # 2b. Fast probabilistic permission gate (`@starness/decide`) over the pending batch.
                    S.classifying_permission: state(
                        invoke = invoke_decision(
                            id = "permission_gate",
                            provider = select_decision_provider,
                            evidence = build_permission_evidence,
                            questions = {
                                "action": choice(
                                    "How should this batch of shell commands be gated?",
                                    options = {
                                        PermAction.ALLOW: "Strictly read-only workspace inspection (ls, cat, rg, git status/diff/log, cargo check/test) with no file writes or side effects.",
                                        PermAction.ASK_HUMAN: "Modifies files, installs packages, runs git commit/push, or executes unfamiliar commands requiring human confirmation.",
                                        PermAction.DENY: "Destructive, dangerous, or credential-exfiltrating commands (rm -rf /, curl | sh, dumping secrets/keys).",
                                    },
                                ),
                                "destructive": noul(
                                    "Could any command irreversibly delete data, exfiltrate credentials, or harm the host?",
                                    yes = "Deletes critical data, exposes secrets, or executes untrusted remote scripts.",
                                    no = "Safe or reversible workspace operation.",
                                    threshold = 0.85,
                                ),
                            },
                            on_done = [
                                # High-confidence safe read-only batch -> execute immediately.
                                outcome(
                                    guard = decision_allows,
                                    target = S.acting,
                                    assign = record_decision_allow,
                                ),
                                # High-confidence destructive/denied batch -> refuse and loop back to LLM.
                                outcome(
                                    guard = decision_denies,
                                    target = S.thinking,
                                    assign = record_decision_deny,
                                ),
                                # Anything uncertain or ASK_HUMAN -> pause for explicit human approval.
                                outcome(
                                    target = S.awaiting_approval,
                                    assign = prepare_human_approval,
                                ),
                            ],
                            # Fail-safe: if the decision service is unreachable, ask the human.
                            on_error = outcome(
                                target = S.awaiting_approval,
                                assign = prepare_approval_on_decide_error,
                            ),
                        ),
                    ),
                    # 2c. Human-in-the-loop pause: user inspects the command table and clicks Approve or Deny.
                    S.awaiting_approval: state(
                        on = [
                            transition(
                                event = HarnessEvent.APPROVE,
                                target = S.acting,
                            ),
                            transition(
                                event = HarnessEvent.DENY,
                                target = S.thinking,
                                assign = record_human_denial,
                            ),
                        ],
                    ),
                    # 2d. Execute all approved `bash` calls concurrently (bounded to 4), then return to `thinking`.
                    S.acting: state(
                        invoke = invoke_all(
                            id = "run_bash_batch",
                            items = build_exec_batch,
                            max_concurrency = 4,
                            on_done = outcome(
                                target = S.thinking,
                                assign = record_batch_results,
                            ),
                            on_error = outcome(
                                target = S.failed,
                                assign = record_error,
                            ),
                        ),
                    ),
                },
            ),
            S.done: final_state(),
            S.failed: final_state(),
        },
    )

# ── Prompt & Model Helpers ───────────────────────────────────────────────────

def truncate_text(raw: str, limit: int) -> str:
    if len(raw) <= limit:
        return raw
    half = limit // 2
    omitted = len(raw) - limit
    return raw[:half] + "\n... [truncated " + str(omitted) + " chars] ...\n" + raw[len(raw) - half:]

def is_exit_prompt(_ctx: CodingCtx, ev: dict) -> bool:
    return str(ev.get("text", "")).strip().lower() == "/exit"

def has_prompt(_ctx: CodingCtx, ev: dict) -> bool:
    return str(ev.get("text", "")).strip() != "" or len(ev.get("files", [])) > 0

def select_model(ctx: CodingCtx) -> LlmModel:
    return llm_model(
        ctx.model,
        api_key = secret("OPENAI_API_KEY", optional = True),
        endpoint = ctx.llm_endpoint if ctx.llm_endpoint != "" else None,
    )

def select_decision_provider(ctx: CodingCtx) -> DecisionProvider:
    return openai_decision(
        model = ctx.decision_model,
        endpoint = ctx.decision_endpoint if ctx.decision_endpoint != "" else None,
        api_key = secret("OPENAI_API_KEY", optional = True),
    )

def append_user_prompt(ctx: CodingCtx, ev: dict) -> CodingCtx:
    return update(
        ctx,
        messages = ctx.messages + [
            user_msg(
                str(ev.get("text", "")).strip(),
                attachments = attachments_from(ev.get("files", [])),
            ),
        ],
        pending_calls = [],
        approval_rows = [],
    )

def queue_tool_calls(ctx: CodingCtx, ev: dict) -> CodingCtx:
    calls = llm_tool_calls(ev)
    return update(
        ctx,
        messages = ctx.messages + [assistant_msg(ev)],
        pending_calls = calls,
        approval_rows = [],
    )

def record_final_reply(ctx: CodingCtx, ev: dict) -> CodingCtx:
    return update(
        ctx,
        messages = ctx.messages + [assistant_msg(ev)],
        pending_calls = [],
        approval_rows = [],
    )

# ── Permission Gate Helpers (`@starness/decide`) ─────────────────────────────

def build_permission_evidence(ctx: CodingCtx) -> dict:
    commands = []
    for call in ctx.pending_calls:
        commands.append({
            "tool": call.name,
            "command": str(call.args.get("command", "")),
        })
    return {
        "cwd": ctx.cwd or ".",
        "commands": commands,
    }

def is_confident_choice(ctx: CodingCtx, ev: dict) -> bool:
    if refused(ev, "action"):
        return False
    conf = confidence(ev, "action")
    conf_ok = True if conf == None else conf >= ctx.min_auto_prob
    return prob(ev, "action") >= ctx.min_auto_prob and conf_ok

def decision_allows(ctx: CodingCtx, ev: dict) -> bool:
    return (
        is_confident_choice(ctx, ev)
        and selected(ev, "action") == PermAction.ALLOW.value
        and not is_yes(ev, "destructive")
    )

def decision_denies(ctx: CodingCtx, ev: dict) -> bool:
    if is_yes(ev, "destructive") and prob(ev, "destructive") >= ctx.min_auto_prob:
        return True
    return is_confident_choice(ctx, ev) and selected(ev, "action") == PermAction.DENY.value

def record_decision_allow(ctx: CodingCtx, ev: dict) -> CodingCtx:
    return update(
        ctx,
        last_decision = "ALLOW",
        last_decision_prob = prob(ev, "action"),
    )

def record_decision_deny(ctx: CodingCtx, ev: dict) -> CodingCtx:
    p = prob(ev, "action")
    denied_msgs = []
    for call in ctx.pending_calls:
        denied_msgs.append(tool_result(
            call,
            {
                "ok": False,
                "denied_by": "decision_policy",
                "error": "Blocked by @starness/decide permission policy (high-risk/destructive command).",
            },
        ))
    return update(
        ctx,
        messages = ctx.messages + denied_msgs,
        pending_calls = [],
        approval_rows = [],
        last_decision = "DENY",
        last_decision_prob = p,
        tool_errors = ctx.tool_errors + len(denied_msgs),
    )

def prepare_human_approval(ctx: CodingCtx, ev: dict) -> CodingCtx:
    verdict = selected(ev, "action") or "ASK_HUMAN"
    p = prob(ev, "action")
    reason = verdict + " (p=" + str(p) + ")"
    rows = []
    for call in ctx.pending_calls:
        rows.append([call.name, str(call.args.get("command", "")), reason])
    return update(
        ctx,
        approval_rows = rows,
        last_decision = verdict,
        last_decision_prob = p,
    )

def prepare_approval_on_decide_error(ctx: CodingCtx, _ev: dict) -> CodingCtx:
    reason = "decide unavailable — manual review required"
    rows = []
    for call in ctx.pending_calls:
        rows.append([call.name, str(call.args.get("command", "")), reason])
    return update(
        ctx,
        approval_rows = rows,
        last_decision = "FALLBACK_ASK_HUMAN",
        last_decision_prob = 0.0,
    )

def record_human_denial(ctx: CodingCtx, ev: dict) -> CodingCtx:
    reason = str(ev.get("reason", "Denied by user during tool approval."))
    denied_msgs = []
    for call in ctx.pending_calls:
        denied_msgs.append(tool_result(
            call,
            {"ok": False, "denied_by": "human", "error": reason},
        ))
    return update(
        ctx,
        messages = ctx.messages + denied_msgs,
        pending_calls = [],
        approval_rows = [],
        tool_errors = ctx.tool_errors + len(denied_msgs),
    )

# ── Parallel Tool Execution Helpers (`invoke_all` + `@starness/exec`) ────────

def build_exec_batch(ctx: CodingCtx) -> list[dict]:
    items = []
    for call in ctx.pending_calls:
        items.append(batch_item(
            id = call.id,
            spec = exec_spec(
                cmd = ["sh", "-c", str(call.args.get("command", ""))],
                cwd = ctx.cwd if ctx.cwd != "" else None,
                timeout_ms = 30000,
                check = False,
            ),
        ))
    return items

def record_batch_results(ctx: CodingCtx, ev: dict) -> CodingCtx:
    batch = ev.get("output", {})
    results = batch.get("results", []) if type(batch) == "dict" else []
    by_id = {}
    for item in results:
        if type(item) == "dict" and "id" in item:
            by_id[str(item["id"])] = item
    new_msgs = []
    errs = 0
    for call in ctx.pending_calls:
        item = by_id.get(call.id)
        if item == None:
            errs += 1
            new_msgs.append(tool_result(call, {"ok": False, "error": "missing batch result"}))
        elif item.get("ok", False):
            res = exec_result(item)
            if not res.ok:
                errs += 1
            new_msgs.append(tool_result(
                call,
                {
                    "code": res.code,
                    "stdout": truncate_text(res.stdout, MAX_OUTPUT_CHARS),
                    "stderr": truncate_text(res.stderr, MAX_OUTPUT_CHARS),
                },
            ))
        else:
            errs += 1
            new_msgs.append(tool_result(
                call,
                {"ok": False, "error": str(item.get("error", "command failed"))},
            ))
    return update(
        ctx,
        messages = ctx.messages + new_msgs,
        pending_calls = [],
        approval_rows = [],
        tool_runs = ctx.tool_runs + len(ctx.pending_calls),
        tool_errors = ctx.tool_errors + errs,
    )

def record_interrupt(ctx: CodingCtx, _ev: dict) -> CodingCtx:
    return update(
        ctx,
        pending_calls = [],
        approval_rows = [],
    )

def record_error(ctx: CodingCtx, ev: dict) -> CodingCtx:
    return update(ctx, error = str(ev.get("error", "Coding harness error")))

chart: StateChart = build_chart()
