# Offline tests for `gmail-draft-responder.star`. workspace-mcp and the models are stubbed: these scenarios verify the
# skip gate, draft/send arguments, human edits and rejection, and error routing, not reply quality.
#   starness test catalog/ops/gmail-draft-responder_test.star

load("gmail-draft-responder.star", "ReviewEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_output",
    "assert_state",
    "assert_terminal",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_decision",
    "stub_llm",
    "stub_mcp",
    "suite",
)

ME = "me@gmail.com"

SEARCH = "\n".join([
    "Found 1 messages matching 'in:inbox is:unread -from:me newer_than:1h':",
    "",
    "📧 MESSAGES:",
    "  1. Message ID: 19b1f0a2c3d4e5f6",
    "     Web Link: https://mail.google.com/mail/u/me@gmail.com/#all/19b1f0a2c3d4e5f6",
    "     Thread ID: 19b1f09e88aa7710",
    "     Thread Link: https://mail.google.com/mail/u/me@gmail.com/#all/19b1f09e88aa7710",
    "",
])

def message(sender, subject, body, extra = []):
    return "\n".join([
        "Subject: " + subject,
        "From: " + sender,
        "Date: Fri, 04 Dec 2026 09:12:00 +0000",
        "Message-ID: <CAF7x9q@mail.gmail.com>",
    ] + extra + ["To: " + ME, "Cc: [not present in Gmail response]", "", "--- BODY ---", body])

QUESTION = message("Ana Ruiz <ana@acme.io>", "Invoice question", "Hi, can you resend the November invoice as PDF? Thanks, Ana")
NEWSLETTER = message("Weekly Digest <noreply@news.substack.com>", "This week in Rust", "Top stories...",
                     extra = ["List-Unsubscribe: <https://substack.com/unsubscribe>", "Precedence: bulk"])

DRAFT_RECEIPT = "Draft created! Draft ID: r-4410922"
SEND_RECEIPT = "Email sent! Message ID: 19b1f1c0ffee0001"
REPLY = {"subject": "Re: Invoice question", "body": "Hi Ana, sure. I'll resend the November invoice as a PDF today."}

def decision(needs_reply = True, automated = False, injection = False):
    yn = lambda b: decision_answer("yes" if b else "no", prob = 0.95)
    return stub_decision(S.assess, answers = {
        "needs_reply": yn(needs_reply), "automated": yn(automated), "prompt_injection": yn(injection),
    })

def threaded(body):
    return lambda call: call.args == {
        "user_google_email": ME, "to": "Ana Ruiz <ana@acme.io>", "subject": "Re: Invoice question", "body": body,
        "thread_id": "19b1f09e88aa7710", "in_reply_to": "<CAF7x9q@mail.gmail.com>",
    }

def sends(n, check = None):
    return assert_invoked("gmail", tool = "send_gmail_message", times = n, check = check)

def drafts(n, check = None):
    return assert_invoked("gmail", tool = "draft_gmail_message", times = n, check = check)

tests = suite(
    machine = chart,
    stubs = [
        stub_mcp("gmail", tool = "search_gmail_messages", result = SEARCH),
        stub_mcp("gmail", tool = "get_gmail_message_content", result = QUESTION),
        decision(),
        stub_llm(S.draft_reply, output = REPLY),
        stub_mcp("gmail", tool = "draft_gmail_message", result = DRAFT_RECEIPT),
        stub_mcp("gmail", tool = "send_gmail_message", result = SEND_RECEIPT),
    ],
    scenarios = [
        scenario(
            name = "customer_email_is_drafted_then_sent_after_approval",
            context = {"user_google_email": ME},
            steps = [assert_state(S.awaiting_human), send_event(ReviewEvent.APPROVE)],
            expect = [
                assert_terminal(S.completed),
                assert_output({"status": "done"}),
                assert_invoked("gmail", tool = "search_gmail_messages", check = lambda call: call.args == {
                    "query": "in:inbox is:unread -from:me newer_than:1h", "page_size": 1, "user_google_email": ME,
                }),
                assert_invoked("gmail", tool = "get_gmail_message_content", check = lambda call: call.args["message_id"] == "19b1f0a2c3d4e5f6"),
                drafts(1, threaded(REPLY["body"])),
                sends(1, threaded(REPLY["body"])),
                assert_context(outcome = "sent", draft_receipt = DRAFT_RECEIPT, send_receipt = SEND_RECEIPT, error = ""),
            ],
        ),
        scenario(
            name = "newsletter_is_skipped_without_drafting",
            context = {"user_google_email": ME},
            stubs = [
                stub_mcp("gmail", tool = "get_gmail_message_content", result = NEWSLETTER),
                decision(needs_reply = False, automated = True),
            ],
            expect = [
                assert_terminal(S.completed),
                assert_not_visited([S.draft_reply, S.save_draft, S.awaiting_human]),
                assert_invoked(S.assess, check = lambda call: "List-Unsubscribe" in call.evidence["headers"]),
                drafts(0),
                sends(0),
                assert_context(outcome = "skipped", reason = "automated or bulk mail"),
            ],
        ),
        scenario(
            name = "edited_reply_is_sent_instead_of_original",
            context = {"user_google_email": ME, "signature": "-- Sam"},
            steps = [
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.APPROVE, {"reply_body": "   "}),  # blank edit is ignored
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.APPROVE, {"reply_body": "Hi Ana, attached. Sorry for the delay!\n\n-- Sam"}),
            ],
            expect = [
                assert_terminal(S.completed),
                drafts(1, threaded(REPLY["body"] + "\n\n-- Sam")),
                sends(1, threaded("Hi Ana, attached. Sorry for the delay!\n\n-- Sam")),
                assert_context(outcome = "sent"),
            ],
        ),
        scenario(
            name = "rejected_draft_is_never_sent",
            context = {"user_google_email": ME},
            steps = [assert_state(S.awaiting_human), send_event(ReviewEvent.REJECT)],
            expect = [assert_terminal(S.completed), drafts(1), sends(0), assert_context(outcome = "discarded")],
        ),
        scenario(
            name = "review_off_stops_after_draft",
            context = {"user_google_email": ME, "review": False},
            expect = [
                assert_terminal(S.completed),
                assert_not_visited([S.awaiting_human]),
                drafts(1),
                sends(0),
                assert_context(outcome = "drafted", draft_receipt = DRAFT_RECEIPT),
            ],
        ),
        scenario(
            name = "empty_inbox_finishes_without_reading",
            stubs = [stub_mcp("gmail", tool = "search_gmail_messages", result = "No messages found for query: 'in:inbox'")],
            expect = [
                assert_terminal(S.completed),
                assert_invoked("gmail", tool = "get_gmail_message_content", times = 0),
                assert_context(outcome = "no_mail"),
            ],
        ),
        scenario(
            name = "gmail_tool_error_fails_without_sending",
            context = {"user_google_email": ME},
            stubs = [stub_mcp("gmail", tool = "draft_gmail_message", error = "MCP tool `gmail.draft_gmail_message` failed: HttpError 403: Insufficient Permission")],
            expect = [
                assert_terminal(S.failed),
                assert_output({"status": "failed"}),
                sends(0),
                assert_context_where(lambda ctx: "Insufficient Permission" in ctx.error, label = "tool error captured"),
            ],
        ),
    ],
)
