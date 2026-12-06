load("@starness/test", "assert_context", "assert_context_where", "assert_invoked", "assert_not_visited", "assert_terminal", "scenario", "send_event", "stub_llm", "stub_mcp", "suite")
load("./gmail-draft-responder.star", "ReviewEvent", "S", "chart")

CTX = {"user_google_email": "me@gmail.com"}

SEARCH_TWO = """Found 2 messages matching query:
1. Message ID: m1
   Thread ID: t1
2. Message ID: m2
   Thread ID: t2
"""

MSG_1 = """From: alice@acme.io
Subject: Q2 Roadmap
Message-ID: <m1@acme.io>
--- BODY ---
Hi! Can we review the Q2 roadmap on Thursday afternoon?
"""

LOAD_TWO = stub_mcp("gmail", tool = "get_gmail_message_content", result = MSG_1)

tests = suite(
    chart,
    scenarios = [
        scenario(
            name = "batch_drafts_reply_skips_newsletter_and_sends_on_approve",
            context = CTX,
            stubs = [
                stub_mcp(S.find_messages, result = SEARCH_TWO),
                LOAD_TWO,
                stub_llm(S.draft_replies, output = {"items": [
                    {"message_id": "m1", "should_reply": True, "skip_reason": "", "subject": "Re: Q2 Roadmap", "body": "Thursday afternoon works — what time is best?"},
                    {"message_id": "m2", "should_reply": False, "skip_reason": "newsletter", "subject": "", "body": ""},
                ]}),
                stub_mcp("gmail", tool = "draft_gmail_message", result = "Draft created! Draft ID: d1"),
                stub_mcp("gmail", tool = "send_gmail_message", result = "Email sent! Message ID: s1"),
            ],
            steps = [send_event(ReviewEvent.APPROVE)],
            expect = [
                assert_terminal(S.completed),
                assert_context(outcome = "sent"),
                assert_context_where(lambda ctx: len(ctx.drafts) == 1 and len(ctx.skipped) == 1, label = "1 drafted and 1 skipped"),
                assert_invoked(S.load_messages, times = 2),
                assert_invoked(S.save_drafts, times = 1),
                assert_invoked(S.send_replies, times = 1),
            ],
        ),
        scenario(
            name = "reject_keeps_drafts_without_sending",
            context = CTX,
            stubs = [
                stub_mcp(S.find_messages, result = SEARCH_TWO),
                LOAD_TWO,
                stub_llm(S.draft_replies, output = {"items": [
                    {"message_id": "m1", "should_reply": True, "skip_reason": "", "subject": "Re: Q2 Roadmap", "body": "Sounds good."},
                    {"message_id": "m2", "should_reply": False, "skip_reason": "newsletter", "subject": "", "body": ""},
                ]}),
                stub_mcp("gmail", tool = "draft_gmail_message", result = "Draft created!"),
            ],
            steps = [send_event(ReviewEvent.REJECT)],
            expect = [
                assert_terminal(S.completed),
                assert_context(outcome = "discarded"),
                assert_not_visited([S.send_replies]),
            ],
        ),
        scenario(
            name = "review_false_stops_after_saving_drafts",
            context = dict(CTX, review = False),
            stubs = [
                stub_mcp(S.find_messages, result = SEARCH_TWO),
                LOAD_TWO,
                stub_llm(S.draft_replies, output = {"items": [
                    {"message_id": "m1", "should_reply": True, "skip_reason": "", "subject": "Re: Q2 Roadmap", "body": "Sounds good."},
                    {"message_id": "m2", "should_reply": False, "skip_reason": "newsletter", "subject": "", "body": ""},
                ]}),
                stub_mcp("gmail", tool = "draft_gmail_message", result = "Draft created!"),
            ],
            expect = [
                assert_terminal(S.completed),
                assert_context(outcome = "drafted"),
                assert_not_visited([S.awaiting_human, S.send_replies]),
            ],
        ),
        scenario(
            name = "all_skipped_finishes_without_creating_drafts",
            context = CTX,
            stubs = [
                stub_mcp(S.find_messages, result = SEARCH_TWO),
                LOAD_TWO,
                stub_llm(S.draft_replies, output = {"items": [
                    {"message_id": "m1", "should_reply": False, "skip_reason": "fyi", "subject": "", "body": ""},
                    {"message_id": "m2", "should_reply": False, "skip_reason": "newsletter", "subject": "", "body": ""},
                ]}),
            ],
            expect = [
                assert_terminal(S.completed),
                assert_context(outcome = "skipped"),
                assert_not_visited([S.save_drafts]),
            ],
        ),
        scenario(
            name = "empty_inbox_ends_with_no_mail",
            context = CTX,
            stubs = [
                stub_mcp(S.find_messages, result = "No messages found."),
            ],
            expect = [
                assert_terminal(S.completed),
                assert_context(outcome = "no_mail"),
                assert_not_visited([S.load_messages]),
            ],
        ),
        scenario(
            name = "mcp_error_routes_to_failed",
            context = CTX,
            stubs = [
                stub_mcp(S.find_messages, error = "OAuth token expired"),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(lambda ctx: "OAuth" in ctx.error, label = "captures OAuth error"),
            ],
        ),
    ],
)
