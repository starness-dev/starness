# Offline deterministic tests for `05_budget_fallback.star` using `@starness/test`.
#
# Run with:
#   starness check examples/05_budget_fallback_test.star
#   starness test examples/05_budget_fallback_test.star

load("05_budget_fallback.star", "S", "budget_fallback")
load(
    "@starness/test",
    "assert_context_where",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "stub_llm",
    "suite",
)

tests = suite(
    machine = budget_fallback,
    scenarios = [
        scenario(
            name = "completes_normally_within_budget",
            context = {"max_steps": 0},
            stubs = [
                stub_llm(
                    S.researching,
                    text = "Finding 1",
                    usage = {"input_tokens": 500, "output_tokens": 200, "reported_cost_usd": 0.01},
                ),
                stub_llm(
                    S.summarizing,
                    text = "Clean final summary",
                    usage = {"input_tokens": 300, "output_tokens": 100, "reported_cost_usd": 0.002},
                ),
            ],
            expect = [
                assert_terminal(S.completed),
                assert_context_where(
                    lambda ctx: ctx.budget_hit == False and ctx.summary == "Clean final summary",
                    label = "completed without hitting budget",
                ),
            ],
        ),
        scenario(
            name = "transitions_to_summarizing_when_max_cost_usd_exceeded",
            context = {"max_steps": 3},
            stubs = [
                stub_llm(
                    S.researching,
                    text = "Expensive step 1",
                    usage = {"input_tokens": 20000, "output_tokens": 4000, "reported_cost_usd": 0.08},
                ),
                stub_llm(
                    S.summarizing,
                    text = "Partial progress summary",
                    usage = {"input_tokens": 400, "output_tokens": 120, "reported_cost_usd": 0.001},
                ),
            ],
            expect = [
                assert_terminal(S.completed),
                assert_visited([S.summarizing]),
                assert_context_where(
                    lambda ctx: ctx.budget_hit == True and ctx.summary == "Partial progress summary",
                    label = "marked budget_hit and produced fallback summary",
                ),
            ],
        ),
    ],
)
