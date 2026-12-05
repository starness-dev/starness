# Read-Only Natural-Language Database Analyst (n8n #2090 "Chat with a database using AI").
#
# Plug-and-play against any existing PostgreSQL database via `psql` (`@starness/exec`):
#   1. On startup (`query_schema`), discovers the live table/column schema from `information_schema`.
#   2. Enforces server-side read-only, 15s time-bounded transactions via `PGOPTIONS` (plus single-
#      statement check and row cap; for production, also use a read-only Postgres role).
#   3. Uses `@starness/decide` to catch ambiguous questions (clarification loop) or sensitive/PII
#      requests before running the bounded query and explaining results.
#
# Run (needs psql, POSTGRES_CONNECTION_URL, OPENAI_API_KEY):
#   starness run catalog/data/postgres-natural-language-analyst.star --events-stdin
#   {"type":"QUESTION","text":"What tables exist and how many rows are in each?"}

load("@starness/decide", "answer", "choice", "invoke_decision", "prob", "selected")
load("@starness/exec", "exec_spec", "invoke_cmd")
load("@starness/llm", "invoke_llm", "llm_structured", "llm_text")
load("@starness/secrets", "secret")

ChatEvent = enum("QUESTION", "CANCEL", "END")
Verdict = enum("CLEAR", "UNCLEAR", "SENSITIVE")

Draft = record(sql = str, clarifying_question = str)

Ctx = record(
    model = field(str, "gpt-6-luna"),
    decision_model = field(str, "gpt-6-luna"),
    db_schema = field(str, "public"),
    max_rows = field(int, 100),
    max_chars = field(int, 8000),
    schema = field(str, ""),
    question = field(str, ""),
    clarifying = field(bool, False),
    draft = field(Draft | None, None),
    sql = field(str, ""),
    rows = field(str, ""),
    truncated = field(bool, False),
    reply = field(str, ""),
    error = field(str, ""),
)

S = state_space(
    "query_schema", "receive_request", "analyzing", "draft_query",
    "safety_decision", "execute_read_only", "explain_results", "closed", "failed",
)

def psql_query(sql: str):
    return exec_spec(
        cmd = ["sh", "-c", 'exec psql "$POSTGRES_CONNECTION_URL" -X -v ON_ERROR_STOP=1 --csv -f -'],
        env = {
            "POSTGRES_CONNECTION_URL": secret("POSTGRES_CONNECTION_URL"),
            "PGOPTIONS": "-c default_transaction_read_only=on -c statement_timeout=15000",
        },
        stdin = sql + "\n",
        timeout_ms = 20000,
    )

def build_chart() -> StateChart:
    return statechart(
        id = "postgres_natural_language_analyst",
        initial = S.query_schema,
        context = Ctx(),
        states = {
            S.query_schema: state(invoke = invoke_cmd(
                cmd = lambda ctx: psql_query(schema_discovery_sql(ctx)),
                on_done = outcome(target = S.receive_request, assign = save_schema),
                on_error = outcome(target = S.failed, assign = record_fatal_error),
            )),
            S.receive_request: state(on = [
                transition(event = ChatEvent.QUESTION, guard = has_text, target = S.analyzing, assign = take_question),
                transition(event = ChatEvent.END, target = S.closed),
            ]),
            S.analyzing: compound_state(
                initial = S.draft_query,
                on = [transition(event = ChatEvent.CANCEL, target = S.receive_request, assign = lambda ctx, _ev: update(ctx, reply = "Cancelled."))],
                states = {
                    S.draft_query: state(invoke = invoke_llm(
                        model = lambda ctx: ctx.model,
                        system = "Draft one read-only PostgreSQL SELECT answering the question using only the discovered schema. " +
                                 "Do not include semicolons or multiple statements. If the measure, time range, or entity is ambiguous, set clarifying_question; otherwise leave it empty.",
                        prompt = lambda ctx: ctx.question,
                        context = lambda ctx: {"db_schema": ctx.db_schema, "schema": ctx.schema},
                        schema = Draft,
                        on_done = outcome(target = S.safety_decision, assign = lambda ctx, ev: update(ctx, draft = llm_structured(ev, Draft))),
                        on_error = outcome(target = S.receive_request, assign = not_run),
                    )),
                    S.safety_decision: state(invoke = invoke_decision(
                        provider = lambda ctx: ctx.decision_model,
                        evidence = lambda ctx: {"question": ctx.question, "sql": ctx.draft.sql, "clarifying_question": ctx.draft.clarifying_question},
                        questions = {"verdict": choice("Is this analytics query clear and appropriate to run?", options = {
                            Verdict.CLEAR: "Specific, unambiguous read-only lookup or aggregate.",
                            Verdict.UNCLEAR: "Measure, time range, or entity is ambiguous; ask the user.",
                            Verdict.SENSITIVE: "Requests bulk PII, credentials, or secrets export.",
                        })},
                        on_done = [
                            outcome(target = S.execute_read_only, guard = approved, assign = bound_sql),
                            outcome(target = S.receive_request, guard = needs_clarification, assign = ask_clarification),
                            outcome(target = S.receive_request, assign = reject),
                        ],
                        on_error = outcome(target = S.receive_request, assign = not_run),
                    )),
                    S.execute_read_only: state(invoke = invoke_cmd(
                        cmd = lambda ctx: psql_query(ctx.sql),
                        on_done = outcome(target = S.explain_results, assign = save_rows),
                        on_error = outcome(target = S.receive_request, assign = not_run),
                    )),
                    S.explain_results: state(invoke = invoke_llm(
                        model = lambda ctx: ctx.model,
                        system = "Answer the question concisely from the CSV rows only, then show the SQL used. Say so if rows are empty. " +
                                 "If the row cap may have been reached or the output was truncated, say the answer may be based on partial data.",
                        prompt = explain_prompt,
                        on_done = outcome(target = S.receive_request, assign = lambda ctx, ev: update(ctx, reply = llm_text(ev), rows = "")),
                        on_error = outcome(target = S.receive_request, assign = lambda ctx, ev: update(
                            ctx, error = str(ev.get("error", "unknown error")), reply = "Query ran but could not be explained.\nSQL: " + ctx.sql, rows = "")),
                    )),
                },
            ),
            S.closed: final_state(output = {"status": "closed"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def schema_discovery_sql(ctx: Ctx) -> str:
    safe_schema = ctx.db_schema.replace("'", "''")
    return ("SELECT table_name, column_name, data_type FROM information_schema.columns " +
            "WHERE table_schema = '" + safe_schema + "' ORDER BY table_name, ordinal_position LIMIT 500")

def save_schema(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, schema = str(ev["output"]["stdout"])[:ctx.max_chars])

def has_text(_ctx: Ctx, ev: dict) -> bool:
    return str(ev.get("text", "")).strip() != ""

def take_question(ctx: Ctx, ev: dict) -> Ctx:
    text = str(ev.get("text", "")).strip()[:2000]
    q = ctx.question + "\nAssistant asked: " + ctx.reply + "\nUser clarified: " + text if ctx.clarifying else text
    return update(ctx, question = q[-4000:], clarifying = False, draft = None, sql = "", rows = "", truncated = False, reply = "", error = "")

def single_statement(sql: str) -> bool:
    body = sql.strip().rstrip(";")
    return body != "" and ";" not in body

def approved(ctx: Ctx, ev: dict) -> bool:
    return (selected(ev, "verdict") == Verdict.CLEAR.value and prob(ev, "verdict") >= 0.85 and
            ctx.draft.clarifying_question == "" and single_statement(ctx.draft.sql))

def needs_clarification(ctx: Ctx, ev: dict) -> bool:
    return selected(ev, "verdict") != Verdict.SENSITIVE.value and single_statement(ctx.draft.sql)

def bound_sql(ctx: Ctx, _ev: dict) -> Ctx:
    return update(ctx, sql = "SELECT * FROM (" + ctx.draft.sql.strip().rstrip(";") + ") AS q LIMIT " + str(ctx.max_rows))

def save_rows(ctx: Ctx, ev: dict) -> Ctx:
    text = str(ev["output"]["stdout"])
    return update(ctx, rows = text[:ctx.max_chars], truncated = len(text) > ctx.max_chars)

def explain_prompt(ctx: Ctx) -> str:
    return "Question: %s\nSQL: %s\nRow cap: %d rows\nOutput truncated at %d chars: %s\nRows:\n%s" % (
        ctx.question, ctx.sql, ctx.max_rows, ctx.max_chars, "yes" if ctx.truncated else "no", ctx.rows)

def ask_clarification(ctx: Ctx, ev: dict) -> Ctx:
    why = str(answer(ev, "verdict").get("rationale", "") or "the request is ambiguous")
    return update(ctx, clarifying = True, reply = ctx.draft.clarifying_question or ("Could you clarify? " + why))

def reject(ctx: Ctx, ev: dict) -> Ctx:
    if not single_statement(ctx.draft.sql):
        return update(ctx, reply = "Not run. Rejected: only a single read-only SQL statement is permitted.")
    why = str(answer(ev, "verdict").get("rationale", "") or "sensitive data export is not permitted")
    return update(ctx, reply = "Not run. Rejected: " + why)

def not_run(ctx: Ctx, ev: dict) -> Ctx:
    err = str(ev.get("error", "unknown error"))
    return update(ctx, error = err, reply = "Not run. " + err.split("\n")[0])

def record_fatal_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "failed loading database schema")))

chart: StateChart = build_chart()
