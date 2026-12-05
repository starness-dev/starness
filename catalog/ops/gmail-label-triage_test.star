# Offline tests for `gmail-label-triage.star`. Gmail and OpenAI are stubbed: these scenarios verify each confidence
# gate, human review, idempotent skipping, errors, and the exact Gmail mutations, not classification quality.
#   starness test catalog/ops/gmail-label-triage_test.star

load("gmail-label-triage.star", "ReviewEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_decision",
    "stub_http",
    "stub_sequence",
    "suite",
)

LABELS = {"labels": [
    {"id": "INBOX", "name": "INBOX"},
    {"id": "Label_1", "name": "AI/Action"},
    {"id": "Label_5", "name": "AI/Receipt"},
    {"id": "Label_9", "name": "Travel"},
]}

def listing(*ids):
    return stub_http(S.list_messages, json = {"messages": [{"id": i, "threadId": "t-" + i} for i in ids], "resultSizeEstimate": len(ids)})

def message(id, labels = ["INBOX", "UNREAD"]):
    return stub_http(json = {
        "id": id, "labelIds": labels, "snippet": "Tracking number 1Z999 arrives Thursday.",
        "payload": {"headers": [{"name": "From", "value": "UPS <mcinfo@ups.com>"}, {"name": "Subject", "value": "Your order #1042 has shipped"}]},
    })

def decision(label, p, auto = True, refused = False, injection = False):
    return stub_decision(S.classify_message, answers = {
        "label": decision_answer(label, prob = p, refused = refused),
        "auto_apply": decision_answer("yes" if auto else "no", prob = 0.95),
        "prompt_injection": decision_answer("yes" if injection else "no", prob = 0.95),
    })

def adds_only(label_id):
    return lambda call: call.method == "POST" and call.url.endswith("/messages/m1/modify") and call.json == {"addLabelIds": [label_id]}

NO_MUTATION = [assert_invoked(S.apply_label, times = 0), assert_invoked(S.create_label, times = 0), assert_context(labeled = {})]

tests = suite(
    machine = chart,
    stubs = [
        stub_http(S.load_labels, json = LABELS),
        listing("m1"),
        stub_sequence(S.fetch_message, items = [message("m1")]),
        decision("AI/Receipt", 0.95),
        stub_http(S.apply_label, json = {"id": "m1", "labelIds": ["INBOX", "UNREAD", "Label_5"]}),
    ],
    scenarios = [
        scenario(
            name = "confident_classification_adds_label_without_touching_content",
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.awaiting_human, S.create_label]),
                assert_invoked(S.list_messages, check = lambda call: "q=in%3Ainbox%20newer_than%3A2d%20-label%3Aai-action%20" in call.url and
                                                                     call.url.endswith("-label%3Aai-notification") and
                                                                     call.headers["Authorization"] == "<secret:GMAIL_ACCESS_TOKEN>"),
                assert_invoked(S.fetch_message, check = lambda call: "format=metadata" in call.url),
                assert_invoked(S.apply_label, times = 1, check = adds_only("Label_5")),
                assert_context(labeled = {"m1": "AI/Receipt"}, error = ""),
            ],
        ),
        scenario(
            name = "confident_classification_creates_missing_label_first",
            stubs = [
                decision("AI/Newsletter", 0.92),
                stub_http(S.create_label, json = {"id": "Label_42", "name": "AI/Newsletter"}),
            ],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.awaiting_human]),
                assert_invoked(S.create_label, times = 1, check = lambda call: call.json["name"] == "AI/Newsletter"),
                assert_invoked(S.apply_label, check = adds_only("Label_42")),
                assert_context_where(lambda ctx: ctx.label_map["AI/Newsletter"] == "Label_42", label = "new label id cached"),
            ],
        ),
        scenario(
            name = "low_label_probability_waits_even_when_model_says_auto_apply",
            stubs = [decision("AI/Receipt", 0.55, auto = True)],
            steps = [
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.APPROVE_LABEL, {"label": "AI/Action"}),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.apply_label, times = 1, check = adds_only("Label_1")),
                assert_context(labeled = {"m1": "AI/Action"}),
            ],
        ),
        scenario(
            name = "auto_apply_no_waits_even_at_high_probability_and_approval_creates_label",
            stubs = [
                decision("AI/FYI", 0.97, auto = False),
                stub_http(S.create_label, json = {"id": "Label_7", "name": "AI/FYI"}),
            ],
            steps = [
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.APPROVE_LABEL),  # accept the pre-filled suggestion
            ],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.awaiting_human, S.create_label, S.apply_label]),
                assert_invoked(S.apply_label, times = 1, check = adds_only("Label_7")),
                assert_context(labeled = {"m1": "AI/FYI"}),
            ],
        ),
        scenario(
            name = "refused_classification_is_skipped_by_human_with_no_mutation",
            stubs = [decision(None, 0.0, refused = True)],
            steps = [
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.APPROVE_LABEL),  # no suggestion and no selection: ignored
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.SKIP_MESSAGE),
            ],
            expect = [assert_terminal(S.done), assert_context(label = "")] + NO_MUTATION,
        ),
        scenario(
            name = "cancel_stops_run_with_no_mutation",
            stubs = [listing("m1", "m2"), decision("AI/Receipt", 0.4)],
            steps = [assert_state(S.awaiting_human), send_event(ReviewEvent.CANCEL)],
            expect = [assert_terminal(S.done), assert_invoked(S.fetch_message, times = 1)] + NO_MUTATION,
        ),
        scenario(
            name = "already_labeled_message_is_skipped_without_classification",
            stubs = [
                listing("m0", "m1"),
                stub_sequence(S.fetch_message, items = [message("m0", labels = ["INBOX", "Label_5"]), message("m1")]),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.fetch_message, times = 2),
                assert_invoked(S.classify_message, times = 1),
                assert_invoked(S.apply_label, times = 1, check = adds_only("Label_5")),
                assert_context(labeled = {"m1": "AI/Receipt"}),
            ],
        ),
        scenario(
            name = "empty_inbox_finishes_without_fetching",
            stubs = [stub_http(S.list_messages, json = {"resultSizeEstimate": 0})],
            expect = [assert_terminal(S.done), assert_invoked(S.fetch_message, times = 0), assert_invoked(S.classify_message, times = 0)],
        ),
        scenario(
            name = "decision_error_fails_with_no_mutation",
            stubs = [stub_decision(S.classify_message, error = "openai: 429 rate limited")],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(lambda ctx: "429 rate limited" in ctx.error, label = "decision error captured"),
            ] + NO_MUTATION,
        ),
        scenario(
            name = "gmail_auth_error_fails_before_any_classification",
            stubs = [stub_http(S.load_labels, status = 401, json = {"error": {"code": 401, "message": "Invalid Credentials"}})],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.list_messages, S.classify_message, S.apply_label]),
                assert_context(error = "Gmail API HTTP 401: Invalid Credentials"),
            ],
        ),
        scenario(
            name = "gmail_transport_error_on_modify_fails",
            stubs = [stub_http(S.apply_label, error = "connection reset by peer")],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(lambda ctx: "connection reset" in ctx.error, label = "transport error captured"),
                assert_context(labeled = {}),
            ],
        ),
        scenario(
            name = "prompt_injection_email_waits_for_human_instead_of_auto_labeling",
            stubs = [decision("AI/Receipt", 0.98, auto = True, injection = True)],
            steps = [assert_state(S.awaiting_human), send_event(ReviewEvent.SKIP_MESSAGE)],
            expect = [assert_terminal(S.done)] + NO_MUTATION,
        ),
    ],
)
