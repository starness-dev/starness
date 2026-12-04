# Live, budgeted evaluation suite for `05_budget_fallback.star` using `@starness/eval`.
#
# Static verification (zero I/O, zero API spend):
#   starness check examples/05_budget_fallback_eval.star
#
# Run live with Harbor-compatible ATIF + reward.json output:
#   starness eval examples/05_budget_fallback_eval.star --out .starness/evals/budget_fallback

load("05_budget_fallback.star", "S", "budget_fallback")
load(
    "@starness/eval",
    "eval_case",
    "eval_suite",
    "grade_final_state",
    "grade_fn",
    "grade_result",
)

evals = eval_suite(
    name = "budget_fallback_eval",
    machine = budget_fallback,
    trials = 1,
    concurrency = 2,
    max_cost_usd = 0.25,
    trial_max_cost_usd = 0.05,
    dataset = [
        eval_case(
            name = "statechart_verification",
            context = {"topic": "statechart verification", "max_steps": 2},
            expected = {"state": "completed", "keyword": "statechart"},
            tags = ["smoke", "budget"],
        ),
        eval_case(
            name = "harbor_atif_format",
            context = {"topic": "Harbor ATIF agent trajectories", "max_steps": 2},
            expected = {"state": "completed", "keyword": "ATIF"},
            tags = ["smoke", "harbor"],
        ),
    ],
    graders = [
        grade_final_state(target = S.completed),
        grade_fn(
            "non_empty_summary",
            lambda run: grade_result(
                score = 1.0 if len(str(run["context"].get("summary", "")).strip()) > 0 else 0.0,
                feedback = "summary length=" + str(len(str(run["context"].get("summary", "")))),
            ),
        ),
        grade_fn(
            "mentions_topic_keyword",
            lambda run: grade_result(
                score = 1.0 if str(run["expected"].get("keyword", "")).lower() in str(run["context"].get("summary", "")).lower() else 0.0,
                feedback = "expected keyword `" + str(run["expected"].get("keyword", "")) + "` in summary",
            ),
            weight = 0.5,
        ),
    ],
)
