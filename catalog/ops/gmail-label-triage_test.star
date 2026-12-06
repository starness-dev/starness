# Offline tests for `gmail-label-triage.star` (workspace-mcp).

load("gmail-label-triage.star", "ReviewEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_terminal",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_decision",
    "stub_mcp",
    "suite",
)

LABELS_JSON = json.encode({"count": 2, "labels": [
    {"id": "Label_1", "name": "AI/Action"},
    {"id": "Label_5", "name": "AI/Receipt"},
]})

SEARCH_ONE = "Found 1 message:\n1. Message ID: m1\n   Thread ID: t1\n"

MSG_1 = "From: billing@vendor.io\nSubject: Invoice #1042\n--- BODY ---\nYour receipt for $49.00.\n"

def decision(label = "AI/Receipt", p = 0.95, auto_apply = "yes", injection = "no"):
    return stub_decision(S.classify_message, answers = {
        "label": decision_answer(answer = label, prob = p),
        "auto_apply": decision_answer(answer = auto_apply, prob = 0.95),
        "prompt_injection": decision_answer(answer = injection, prob = 0.99),
    })

tests = suite(
    chart,
    stubs = [
        stub_mcp(S.load_labels, result = LABELS_JSON),
        stub_mcp(S.list_messages, result = SEARCH_ONE),
        stub_mcp(S.fetch_message, result = MSG_1),
        decision("AI/Receipt", 0.95),
        stub_mcp(S.apply_label, result = "Labels updated."),
    ],
    scenarios = [
        scenario(
            name = "confident_classification_adds_existing_label",
            context = {"user_google_email": "me@gmail.com"},
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.awaiting_human, S.create_label]),
                assert_invoked(S.apply_label, times = 1),
                assert_context(labeled = {"m1": "AI/Receipt"}, error = ""),
            ],
        ),
        scenario(
            name = "confident_classification_creates_missing_label_first",
            context = {"user_google_email": "me@gmail.com"},
            stubs = [
                decision("AI/Newsletter", 0.92),
                stub_mcp(S.create_label, result = "Label created successfully!\nName: AI/Newsletter\nID: Label_42"),
            ],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.awaiting_human]),
                assert_invoked(S.create_label, times = 1),
                assert_context_where(lambda ctx: ctx.label_map["AI/Newsletter"] == "Label_42", label = "caches created label id"),
            ],
        ),
        scenario(
            name = "low_confidence_waits_for_human_override",
            context = {"user_google_email": "me@gmail.com"},
            stubs = [decision("AI/FYI", 0.62, auto_apply = "no")],
            steps = [send_event(ReviewEvent.APPROVE_LABEL, {"label": "AI/Action"})],
            expect = [
                assert_terminal(S.done),
                assert_context(labeled = {"m1": "AI/Action"}),
            ],
        ),
        scenario(
            name = "prompt_injection_routes_to_human_skip",
            context = {"user_google_email": "me@gmail.com"},
            stubs = [decision("AI/Receipt", 0.99, injection = "yes")],
            steps = [send_event(ReviewEvent.SKIP_MESSAGE)],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.apply_label]),
                assert_context(labeled = {}),
            ],
        ),
        scenario(
            name = "mcp_error_routes_to_failed",
            context = {"user_google_email": "me@gmail.com"},
            stubs = [stub_mcp(S.list_messages, error = "OAuth expired")],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(lambda ctx: "OAuth" in ctx.error, label = "captures MCP error"),
            ],
        ),
    ],
)
