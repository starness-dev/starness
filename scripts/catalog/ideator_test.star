load("ideator.star", "CatalogPlan", "S", "WorkflowSpec", "chart")
load(
    "@starness/test",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_output",
    "assert_terminal",
    "scenario",
    "stub_cmd",
    "stub_http",
    "stub_llm",
    "suite",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_http(
            "n8n_page_1",
            status = 200,
            json = {
                "workflows": [
                    {
                        "id": 11807,
                        "name": "Answer multi-channel support queries with OpenAI RAG and Supabase",
                        "totalViews": 2462,
                        "description": "Route and draft replies for incoming support tickets.",
                        "nodes": [{"displayName": "Slack"}, {"displayName": "Postgres"}],
                    },
                ],
            },
        ),
        stub_http(
            "n8n_page_2",
            status = 200,
            json = {
                "workflows": [
                    {
                        "id": 5148,
                        "name": "Local Chatbot with Retrieval Augmented Generation (RAG)",
                        "totalViews": 28717,
                        "description": "Local RAG over PDFs with vector search.",
                        "nodes": [{"displayName": "AI Agent"}, {"displayName": "Qdrant"}],
                    },
                ],
            },
        ),
        stub_llm(
            S.curate_specs,
            output = CatalogPlan(
                workflows = [
                    WorkflowSpec(
                        slug = "multichannel_support_rag",
                        category = "support",
                        title = "Multi-Channel Support Triage & Draft Reply",
                        n8n_id = "11807",
                        n8n_name = "Answer multi-channel support queries with OpenAI RAG and Supabase",
                        n8n_views = 2462,
                        problem = "Triage incoming support queries with calibrated confidence and draft grounded replies.",
                        real_integrations = ["Slack Webhook", "Postgres MCP"],
                        starness_pattern = "@starness/decide + HITL approval",
                        needs_ui_sheet = True,
                        key_scenarios = ["high_confidence_auto_replies", "low_confidence_pauses_for_human"],
                    ),
                    WorkflowSpec(
                        slug = "local_doc_rag_qa",
                        category = "research",
                        title = "Local Document Q&A with Citation Verification",
                        n8n_id = "5148",
                        n8n_name = "Local Chatbot with Retrieval Augmented Generation (RAG)",
                        n8n_views = 28717,
                        problem = "Answer questions over local docs and verify citations before replying.",
                        real_integrations = ["Local exec / ripgrep", "Structured LLM"],
                        starness_pattern = "compound_state + structured LLM",
                        needs_ui_sheet = False,
                        key_scenarios = ["grounded_answer_succeeds", "missing_docs_fails_cleanly"],
                    ),
                ],
            ),
        ),
        stub_cmd(S.write_plan, exit_code = 0, stdout = "Wrote 2 workflow specs to catalog/plan.json"),
    ],
    scenarios = [
        scenario(
            name = "fetches_top_viewed_n8n_pages_and_writes_plan",
            context = {"target_count": 2, "pages": 2, "top_candidates": 2},
            expect = [
                assert_terminal(S.done),
                assert_output({"status": "done"}),
                assert_not_visited([S.failed]),
                assert_invoked(S.curate_specs, times = 1),
                assert_invoked(S.write_plan, times = 1),
                assert_context_where(
                    lambda ctx: len(ctx.n8n_candidates) == 2 and ctx.n8n_candidates[0]["id"] == "5148" and len(ctx.plan_workflows) == 2,
                    label = "ranked by totalViews desc (5148 first) and 2 curated specs saved",
                ),
            ],
        ),
        scenario(
            name = "llm_failure_routes_to_failed_without_writing_plan",
            context = {"target_count": 2, "pages": 2},
            stubs = [
                stub_llm(S.curate_specs, error = "rate limit exceeded"),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.write_plan, times = 0),
            ],
        ),
    ],
)
