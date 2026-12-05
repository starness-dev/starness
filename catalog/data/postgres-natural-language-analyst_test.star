# Offline tests for `postgres-natural-language-analyst.star`.
#   starness test catalog/data/postgres-natural-language-analyst_test.star

load("postgres-natural-language-analyst.star", "ChatEvent", "S", "Verdict", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_cmd",
    "stub_decision",
    "stub_llm",
    "stub_sequence",
    "suite",
)

DISCOVERED_SCHEMA = "table_name,column_name,data_type\norders,id,integer\norders,status,text"
SQL = "SELECT count(*) FROM orders WHERE shipped_at >= now() - interval '7 days'"
REVENUE_SQL = "SELECT sum(total_cents) FROM orders WHERE shipped_at >= now() - interval '7 days'"

def bounded(sql):
    return "SELECT * FROM (" + sql + ") AS q LIMIT 100"

def ask(text):
    return send_event(ChatEvent.QUESTION, {"text": text})

def draft(sql = SQL, clarifying_question = "", target = None):
    return stub_llm(target, output = {"sql": sql, "clarifying_question": clarifying_question})

def verdict(v, p = 0.95, why = "", target = None):
    return stub_decision(target, answers = {"verdict": decision_answer(v, prob = p, rationale = why)})

tests = suite(
    machine = chart,
    stubs = [
        stub_cmd(S.query_schema, stdout = DISCOVERED_SCHEMA),
        draft(target = S.draft_query),
        verdict(Verdict.CLEAR, target = S.safety_decision),
        stub_cmd(S.execute_read_only, stdout = "count\n42\n"),
        stub_llm(S.explain_results, text = "42 orders shipped in the last 7 days."),
    ],
    scenarios = [
        scenario(
            name = "discovers_schema_then_runs_bounded_sql_and_explains_it",
            steps = [ask("How many orders shipped last week?"), assert_state(S.receive_request), send_event(ChatEvent.END)],
            expect = [
                assert_terminal(S.closed),
                assert_visited([S.query_schema, S.receive_request, S.draft_query, S.safety_decision, S.execute_read_only, S.explain_results, S.closed]),
                assert_context(schema = DISCOVERED_SCHEMA, error = "", rows = "", sql = bounded(SQL), reply = "42 orders shipped in the last 7 days."),
                assert_invoked(S.query_schema, times = 1),
                assert_invoked(S.execute_read_only, times = 1),
            ],
        ),
        scenario(
            name = "multi_statement_injection_rejected_before_psql",
            stubs = [
                draft(sql = "SELECT 1; SET default_transaction_read_only = off; DELETE FROM orders", target = S.draft_query),
            ],
            steps = [ask("Try sneaky multi-statement")],
            expect = [
                assert_quiescent(S.receive_request),
                assert_not_visited([S.execute_read_only]),
                assert_context_where(lambda ctx: "single read-only SQL statement" in ctx.reply, label = "multi-statement rejected"),
            ],
        ),
        scenario(
            name = "oversized_result_is_truncated_and_disclosed",
            context = {"max_chars": 10},
            stubs = [stub_cmd(S.execute_read_only, stdout = "id\n1\n2\n3\n4\n5\n")],
            steps = [ask("List order ids")],
            expect = [
                assert_quiescent(S.receive_request),
                assert_invoked(S.explain_results, times = 1, check = lambda call: "truncated at 10 chars: yes" in call.prompt),
            ],
        ),
        scenario(
            name = "unclear_question_asks_then_runs_after_clarification",
            stubs = [
                stub_sequence(S.draft_query, items = [
                    draft(sql = REVENUE_SQL, clarifying_question = "Gross or net revenue, and over what period?"),
                    draft(sql = REVENUE_SQL),
                ]),
                stub_sequence(S.safety_decision, items = [verdict(Verdict.UNCLEAR), verdict(Verdict.CLEAR)]),
                stub_cmd(S.execute_read_only, stdout = "sum\n1234500\n"),
            ],
            steps = [ask("How is revenue?"), assert_state(S.receive_request), ask("Gross, last 7 days")],
            expect = [
                assert_quiescent(S.receive_request),
                assert_invoked(S.query_schema, times = 1),
                assert_invoked(S.draft_query, times = 2),
                assert_invoked(S.execute_read_only, times = 1),
                assert_context(clarifying = False, error = ""),
            ],
        ),
        scenario(
            name = "sensitive_pii_request_rejected_before_database_access",
            stubs = [
                draft(sql = "SELECT email, password_hash FROM users", target = S.draft_query),
                verdict(Verdict.SENSITIVE, p = 0.99, why = "Requests bulk credentials export.", target = S.safety_decision),
            ],
            steps = [ask("Dump all user emails and password hashes")],
            expect = [
                assert_quiescent(S.receive_request),
                assert_not_visited([S.execute_read_only]),
                assert_context(reply = "Not run. Rejected: Requests bulk credentials export."),
            ],
        ),
        scenario(
            name = "schema_discovery_failure_routes_to_failed",
            stubs = [stub_cmd(S.query_schema, exit_code = 2, stderr = "psql: error: connection refused")],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.receive_request, S.draft_query]),
                assert_context_where(lambda ctx: "connection refused" in ctx.error, label = "startup schema error captured"),
            ],
        ),
        scenario(
            name = "database_read_only_rejection_surfaces_cleanly",
            stubs = [stub_cmd(S.execute_read_only, exit_code = 1, stderr = "ERROR: cannot execute DELETE in a read-only transaction")],
            steps = [ask("Delete cancelled orders")],
            expect = [
                assert_quiescent(S.receive_request),
                assert_context_where(lambda ctx: "read-only transaction" in ctx.reply, label = "DB read-only error surfaced"),
            ],
        ),
    ],
)
