# Offline tests for `meeting-slot-proposals.star`. OpenAI, Google Calendar freeBusy, and workspace-mcp are stubbed with
# their real response shapes; scenarios cover the classification gate, human approval, the pre-send re-check, and
# fail-closed handling of bad calendar data, invalid drafts, and service errors. Nothing is ever booked.
#   starness test catalog/scheduling/meeting-slot-proposals_test.star

load("meeting-slot-proposals.star", "ReviewEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_decision",
    "stub_llm",
    "stub_mcp",
    "stub_sequence",
    "suite",
)

EMAIL = {
    "user_google_email": "me@gmail.com",
    "message_id": "<CAF123@mail.gmail.com>",
    "thread_id": "18c4f2a9b1",
    "sender": "Ana Ruiz <ana@acme.io>",
    "subject": "Quick sync next week?",
    "body": "Hi! Could we grab 30 minutes Tuesday or Wednesday afternoon (CET) to go over the Q1 plan?",
    "received_at": "2026-12-03T09:12:00Z",
}
WINDOW = {"timeMin": "2026-12-08T12:00:00Z", "timeMax": "2026-12-09T17:00:00Z"}
CONSTRAINTS = {
    "window_start": WINDOW["timeMin"], "window_end": WINDOW["timeMax"], "duration_minutes": 30,
    "timezone_label": "CET", "topic": "Q1 plan", "notes": "Tuesday or Wednesday afternoon",
}

SLOT_A = {"start": "2026-12-08T14:00:00Z", "end": "2026-12-08T14:30:00Z"}
SLOT_B = {"start": "2026-12-09T13:00:00Z", "end": "2026-12-09T13:30:00Z"}
BUSY = {"start": "2026-12-08T15:00:00Z", "end": "2026-12-08T16:00:00Z"}
SLOTS = [SLOT_A, SLOT_B, {"start": "2026-12-09T14:00:00Z", "end": "2026-12-09T14:30:00Z"},
         {"start": "2026-12-09T15:00:00Z", "end": "2026-12-09T15:30:00Z"}]
TAKEN = {"start": "2026-12-08T13:45:00Z", "end": "2026-12-08T14:15:00Z"}  # overlaps SLOT_A

RECEIPT = "Email sent! Message ID: 19a0c7e2f3"

def classify(answer, p = 0.95):
    return stub_decision(S.classify_request, answers = {"is_meeting_request": decision_answer(answer, prob = p)})

def calendar(*busy):
    """workspace-mcp `query_freebusy` text response format."""
    lines = [
        "Free/Busy information for me@gmail.com:",
        "Time range: %s to %s" % (WINDOW["timeMin"], WINDOW["timeMax"]),
        "",
        "Calendar: primary",
    ]
    if not busy:
        lines.append("  Status: Free (no busy periods)")
    else:
        lines.append("  Busy periods: %d" % len(busy))
        for b in busy:
            lines.append("    - %s to %s" % (b["start"], b["end"]))
    return "\n".join(lines)

def freebusy(state, *busy):
    return stub_mcp(state, result = calendar(*busy))

def reply(subject, *slots):
    return {"output": {"subject": subject, "reply_body": "Would any of these work? " + subject, "proposed_slots": list(slots)}}

def draft(subject, *slots):
    return stub_llm(output = reply(subject, *slots)["output"])

def redraft_on_feedback(call):
    """Drafts react to what reached the prompt, so the final sent subject proves the feedback was delivered."""
    if "Prefer Wednesday" in call.prompt:
        return reply("Re: v3", SLOT_B)
    if "overlaps a busy block" in call.prompt:
        return reply("Re: v2", SLOT_A)
    return reply("Re: v1", {"start": "2026-12-08T15:15:00Z", "end": "2026-12-08T15:45:00Z"})  # overlaps BUSY

def redraft_on_conflict(call):
    return reply("Re: v2", SLOT_B) if "now busy during 2026-12-08T14:00:00Z" in call.prompt else reply("Re: v1", SLOT_A)

def sends(n):
    return assert_invoked("workspace", tool = "send_gmail_message", times = n)

def queried_window(call):
    return call.args == {
        "user_google_email": "me@gmail.com",
        "time_min": WINDOW["timeMin"],
        "time_max": WINDOW["timeMax"],
        "calendar_ids": ["primary"],
    }

def sent(subject):
    return assert_invoked("workspace", tool = "send_gmail_message", times = 1, check = lambda call: call.args == {
        "user_google_email": "me@gmail.com", "to": "Ana Ruiz <ana@acme.io>", "subject": subject,
        "body": "Would any of these work? " + subject, "thread_id": "18c4f2a9b1",
        "in_reply_to": "<CAF123@mail.gmail.com>", "references": "<CAF123@mail.gmail.com>",
    })

def fails_closed(name, error, stubs, steps = [], attempted_sends = 0):
    return scenario(
        name = name,
        context = EMAIL,
        stubs = stubs,
        steps = steps,
        expect = [assert_terminal(S.failed), sends(attempted_sends), assert_context_where(
            lambda ctx: ctx.outcome == "failed" and error in ctx.error, label = "error mentions " + repr(error))],
    )

tests = suite(
    machine = chart,
    stubs = [
        classify("yes"),
        stub_llm(S.extract_constraints, output = CONSTRAINTS),
        freebusy(S.check_availability, BUSY),
        freebusy(S.recheck_availability, BUSY),
        stub_sequence(S.draft_proposal, items = [draft("Re: Quick sync", SLOT_A, SLOT_B)]),
        stub_mcp("workspace", tool = "send_gmail_message", result = RECEIPT),
    ],
    scenarios = [
        scenario(
            name = "approved_proposal_is_rechecked_then_sent",
            context = EMAIL,
            steps = [assert_state(S.awaiting_approval), send_event(ReviewEvent.APPROVE)],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.check_availability, times = 1, check = queried_window),
                assert_invoked(S.recheck_availability, times = 1, check = queried_window),
                sent("Re: Quick sync"),
                assert_context(outcome = "sent", send_receipt = RECEIPT, classification_uncertain = False),
            ],
        ),
        scenario(
            name = "confident_non_meeting_email_is_ignored",
            context = EMAIL,
            stubs = [classify("no", p = 0.97)],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.extract_constraints, S.check_availability, S.awaiting_approval]),
                assert_context(outcome = "ignored"),
                sends(0),
            ],
        ),
        scenario(
            name = "uncertain_classification_is_flagged_and_rejection_sends_nothing",
            context = EMAIL,
            stubs = [classify("no", p = 0.6)],
            steps = [assert_state(S.awaiting_approval), send_event(ReviewEvent.REJECT)],
            expect = [assert_terminal(S.done), assert_context(outcome = "rejected", classification_uncertain = True), sends(0)],
        ),
        scenario(
            name = "invalid_draft_retries_and_revise_sends_the_revised_reply",
            context = EMAIL,
            stubs = [stub_llm(S.draft_proposal, respond = redraft_on_feedback)],
            steps = [
                assert_state(S.awaiting_approval),
                send_event(ReviewEvent.REVISE, {"comments": [{"heading": "Proposed slots", "quote": "", "comment": "Prefer Wednesday"}]}),
                assert_state(S.awaiting_approval),
                send_event(ReviewEvent.APPROVE),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.draft_proposal, times = 3),
                sent("Re: v3"),
                assert_context(outcome = "sent", feedback = "", draft_attempts = 0),
            ],
        ),
        scenario(
            name = "changed_calendar_stops_send_until_renewed_approval",
            context = EMAIL,
            stubs = [
                freebusy(S.recheck_availability, BUSY, TAKEN),
                stub_llm(S.draft_proposal, respond = redraft_on_conflict),
            ],
            steps = [send_event(ReviewEvent.APPROVE)],
            expect = [
                assert_quiescent(S.awaiting_approval),
                sends(0),
                assert_invoked(S.draft_proposal, times = 2),
                assert_context(recheck_conflicts = 1, conflict_reason = "Calendar changed; now busy during 2026-12-08T14:00:00Z-2026-12-08T14:30:00Z"),
                assert_context_where(lambda ctx: ctx.draft.subject == "Re: v2", label = "redrafted reply awaits approval"),
            ],
        ),
        fails_closed("calendar_mcp_error", "Invalid Credentials", [stub_mcp(S.check_availability, error = "Invalid Credentials")]),
        fails_closed("per_calendar_error", "notFound", [stub_mcp(S.check_availability, result = "Calendar: primary\n  Errors:\n    - global: notFound\n")]),
        fails_closed("requested_calendar_missing", "No free/busy data", [stub_mcp(S.check_availability, result = "No free/busy information found.")]),
        fails_closed("noncanonical_busy_timestamp", "noncanonical", [freebusy(S.check_availability, {"start": "2026-12-08T15:00:00.000+01:00", "end": BUSY["end"]})]),
        fails_closed("impossible_calendar_date", "noncanonical", [freebusy(S.check_availability, {"start": "2026-02-31T10:00:00Z", "end": "2026-02-31T11:00:00Z"})]),
        fails_closed("wrong_duration_exhausts_draft_retries", "does not last exactly 30 minutes", [
            stub_sequence(S.draft_proposal, items = [draft("Re: long", {"start": "2026-12-08T14:00:00Z", "end": "2026-12-08T15:00:00Z"})], repeat_last = True),
        ]),
        fails_closed("repeated_calendar_conflicts_exhaust_budget", "kept conflicting", [
            freebusy(S.check_availability),
            stub_sequence(S.draft_proposal, items = [draft("Re: v%d" % i, s) for i, s in enumerate(SLOTS)]),
            stub_sequence(S.recheck_availability, items = [stub_mcp(result = calendar(*SLOTS[:i + 1])) for i in range(4)]),
        ], steps = [send_event(ReviewEvent.APPROVE)] * 4),
        fails_closed("gmail_send_error", "Insufficient Permission", [
            # check_tool_error turns workspace-mcp's isError result into on_error with this message.
            stub_mcp("workspace", tool = "send_gmail_message", error = "MCP tool `workspace.send_gmail_message` failed: HttpError 403: Insufficient Permission"),
        ], steps = [send_event(ReviewEvent.APPROVE)], attempted_sends = 1),
    ],
)
