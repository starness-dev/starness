load("author.star", "AuthorReport", "CodeReview", "DesignReview", "S", "WorkflowDesign", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_output",
    "assert_terminal",
    "scenario",
    "stub_agent",
    "stub_cmd",
    "stub_http",
    "stub_sequence",
    "suite",
)

SPEC_WITH_N8N = '{"workflows":[{"slug":"read-only-postgres-analyst","category":"data","n8n_id":"2090","needs_ui_sheet":false}]}'
SPEC_NO_N8N = '{"workflows":[{"slug":"pr-specialist-review","category":"acp","needs_ui_sheet":false}]}'

SAMPLE_N8N_JSON = {
    "workflow": {
        "workflow": {
            "nodes": [
                {"name": "Note", "type": "n8n-nodes-base.stickyNote", "parameters": {}},
                {"name": "Postgres", "type": "n8n-nodes-base.postgresTool", "parameters": {}},
                {"name": "AI Agent", "type": "@n8n/n8n-nodes-langchain.agent", "parameters": {}},
            ],
            "connections": {
                "AI Agent": {"main": [[{"node": "Postgres"}]]},
            },
        },
    },
}

CLEAN_DESIGN = WorkflowDesign(
    states = ["load_schema", "triage", "draft_sql", "run_query", "reply", "done", "failed"],
    integrations = ["Postgres MCP Pro (--access-mode=restricted)", "OpenAI", "Slack chat.postMessage"],
    secrets = ["ANALYTICS_DATABASE_URI", "OPENAI_API_KEY", "SLACK_BOT_TOKEN"],
    estimated_lines = 120,
    do_not_build = ["SQL parser/lexer", "custom retry loops"],
    summary = "Lean 7-state read-only Postgres analyst delegating read-only enforcement to postgres-mcp.",
)

CLEAN_AUTHOR_REPORT = AuthorReport(
    star_path = "catalog/data/read-only-postgres-analyst.star",
    test_path = "catalog/data/read-only-postgres-analyst_test.star",
    ui_path = "",
    notes = "118 lines, 7 states",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_cmd(S.load_spec, exit_code = 0, stdout = SPEC_WITH_N8N),
        stub_http(S.fetch_n8n_reference, status = 200, json = SAMPLE_N8N_JSON),
        stub_agent(S.design_scope, artifacts = {"submit_design": CLEAN_DESIGN}),
        stub_agent(S.review_design, artifacts = {"submit_design_review": DesignReview(approved = True, feedback = "")}),
        stub_agent(S.implement_workflow, artifacts = {"submit_workflow_files": CLEAN_AUTHOR_REPORT}),
        stub_cmd(S.verify_workflow, exit_code = 0, stdout = "Summary: 5 passed, 0 failed"),
        stub_agent(S.review_implementation, artifacts = {"submit_code_review": CodeReview(approved = True, feedback = "")}),
    ],
    scenarios = [
        scenario(
            name = "full_design_review_implement_verify_review_happy_path",
            context = {"slug": "read-only-postgres-analyst"},
            expect = [
                assert_terminal(S.done),
                assert_output({"status": "done"}),
                assert_not_visited([S.exhausted, S.failed]),
                assert_invoked(S.fetch_n8n_reference, times = 1),
                assert_invoked(S.design_scope, times = 1),
                assert_invoked(S.review_design, times = 1),
                assert_invoked(S.implement_workflow, times = 1),
                assert_invoked(S.verify_workflow, times = 1),
                assert_invoked(S.review_implementation, times = 1),
                assert_context(n8n_node_count = 2),
                assert_context_where(
                    lambda ctx: "AI Agent -> Postgres" in ctx.n8n_reference,
                    label = "n8n connection edge captured in reference",
                ),
            ],
        ),
        scenario(
            name = "design_reviewer_trims_bloated_design_before_coding",
            context = {"slug": "read-only-postgres-analyst"},
            stubs = [
                stub_sequence(
                    S.review_design,
                    items = [
                        stub_agent(artifacts = {"submit_design_review": DesignReview(approved = False, feedback = "Drop the hand-rolled SQL parser; use postgres-mcp --access-mode=restricted.")}),
                        stub_agent(artifacts = {"submit_design_review": DesignReview(approved = True, feedback = "")}),
                    ],
                ),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.design_scope, times = 2),
                assert_invoked(S.review_design, times = 2),
                assert_invoked(S.implement_workflow, times = 1),
            ],
        ),
        scenario(
            name = "line_cap_verify_failure_loops_back_to_builder",
            context = {"slug": "read-only-postgres-analyst"},
            stubs = [
                stub_sequence(
                    S.verify_workflow,
                    items = [
                        stub_cmd(exit_code = 1, stderr = "ERROR: read-only-postgres-analyst.star is 589 lines (hard cap 220)."),
                        stub_cmd(exit_code = 0, stdout = "Summary: 5 passed, 0 failed"),
                    ],
                ),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.implement_workflow, times = 2),
                assert_invoked(S.verify_workflow, times = 2),
                assert_invoked(S.review_implementation, times = 1),
            ],
        ),
        scenario(
            name = "code_reviewer_requests_trim_then_approves_second_pass",
            context = {"slug": "read-only-postgres-analyst"},
            stubs = [
                stub_sequence(
                    S.review_implementation,
                    items = [
                        stub_agent(artifacts = {"submit_code_review": CodeReview(approved = False, feedback = "Remove unused helper functions.")}),
                        stub_agent(artifacts = {"submit_code_review": CodeReview(approved = True, feedback = "")}),
                    ],
                ),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.implement_workflow, times = 2),
                assert_invoked(S.verify_workflow, times = 2),
                assert_invoked(S.review_implementation, times = 2),
            ],
        ),
        scenario(
            name = "skips_n8n_fetch_when_n8n_id_empty",
            context = {"slug": "pr-specialist-review"},
            stubs = [
                stub_cmd(S.load_spec, exit_code = 0, stdout = SPEC_NO_N8N),
            ],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.fetch_n8n_reference, S.failed]),
                assert_invoked(S.fetch_n8n_reference, times = 0),
            ],
        ),
    ],
)
