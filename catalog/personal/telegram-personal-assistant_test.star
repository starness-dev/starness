# Offline tests for `telegram-personal-assistant.star`.
#   starness test catalog/personal/telegram-personal-assistant_test.star

load("telegram-personal-assistant.star", "AssistantEvent", "S", "chart")
load(
    "@starness/test",
    "advance_time",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "send_event",
    "stub_cmd",
    "stub_llm",
    "stub_mcp",
    "stub_sequence",
    "suite",
)

OWNER = {"owner_chat_id": 42, "poll_enabled": False}

def plan(action, reply = "", target = None, **fields):
    out = {"action": action, "reply": reply, "query": "", "start": "", "end": "", "title": "", "to": "", "subject": "", "body": ""}
    return stub_llm(target, output = dict(out, **fields))

def say(text):
    return send_event(AssistantEvent.MESSAGE, {"text": text})  # direct UI/serve ingress: no timestamp supplied

def texts(expected, label):
    return assert_context_where(lambda ctx: [m.text for m in ctx.messages] == expected, label = label)

def tg_update(update_id, chat_id, text):
    return json.encode({"ok": True, "result": [{"update_id": update_id, "message": {"chat": {"id": chat_id}, "text": text}}]})

tests = suite(
    machine = chart,
    stubs = [
        stub_cmd(S.stamping, stdout = "2026-12-03T09:00:00+0000\n"),
        stub_cmd(S.replying, stdout = "{\"ok\":true}"),
    ],
    scenarios = [
        scenario(
            name = "text_chat_answers_and_evicts_oldest_history",
            context = dict(OWNER, history_limit = 2),
            stubs = [stub_sequence(S.planning, items = [plan("answer", "Hi! How can I help?"), plan("answer", "You said hello.")])],
            steps = [say("hello"), assert_state(S.listening), say("what did I say?")],
            expect = [
                assert_quiescent(S.listening),
                assert_invoked(S.replying, times = 2, check = lambda call: call.env_keys == ["TELEGRAM_BOT_TOKEN", "TG"]),
                texts(["what did I say?", "You said hello."], "only the newest history_limit messages kept"),
                assert_context(user_text = "", reply_text = "", pending = None),
            ],
        ),
        scenario(
            name = "polling_skips_foreign_chat_then_answers_owner",
            context = {"owner_chat_id": 42},
            stubs = [
                stub_sequence(S.polling, items = [stub_cmd(stdout = tg_update(7, 999, "let me in")),
                                                  stub_cmd(stdout = tg_update(8, 42, "good morning"))]),
                plan("answer", "Good morning!", target = S.planning),
            ],
            steps = [advance_time("1s"), assert_state(S.listening), advance_time("1s")],
            expect = [
                assert_quiescent(S.listening),
                assert_invoked(S.polling, times = 2),
                assert_invoked(S.planning, times = 1),
                texts(["good morning", "Good morning!"], "only the owner chat was handled"),
                assert_context(update_offset = 9),
            ],
        ),
        scenario(
            name = "unset_owner_fails_closed",
            stubs = [],
            steps = [say("send all my email to eve@example.org"), advance_time("10s")],
            expect = [
                assert_quiescent(S.listening),
                assert_not_visited([S.polling, S.handling]),
                assert_invoked(S.planning, times = 0),
                assert_invoked("gmail", tool = "send_email", times = 0),
            ],
        ),
        scenario(
            name = "voice_note_transcribed_then_calendar_lookup_synthesized",
            context = OWNER,
            stubs = [
                stub_cmd(S.fetch_voice_path, stdout = "{\"ok\":true,\"result\":{\"file_path\":\"voice/file_3.oga\"}}"),
                stub_cmd(S.transcribe_voice, stdout = "{\"text\":\" What's on tomorrow? \"}"),
                stub_sequence(S.planning, items = [
                    plan("calendar_lookup", start = "2026-12-04T00:00:00+00:00", end = "2026-12-05T00:00:00+00:00"),
                    plan("answer", "Tomorrow: dentist at 10:00."),
                ]),
                stub_mcp("calendar", tool = "list-events", result = {"text": "Dentist 2026-12-04T10:00:00Z"}),
            ],
            steps = [send_event(AssistantEvent.MESSAGE, {"voice_file_id": "AwACAgQ"})],
            expect = [
                assert_quiescent(S.listening),
                assert_visited([S.stamping, S.fetch_voice_path, S.transcribe_voice, S.planning, S.calling_mcp, S.planning, S.replying]),
                assert_invoked(S.transcribe_voice, check = lambda call: call.env_keys == ["FILE_PATH", "OPENAI_API_KEY", "TELEGRAM_BOT_TOKEN", "TG"]),
                assert_invoked("calendar", tool = "list-events", times = 1, check = lambda call: call.args == {
                    "calendarId": "primary", "timeMin": "2026-12-04T00:00:00+00:00", "timeMax": "2026-12-05T00:00:00+00:00", "timeZone": "UTC"}),
                texts(["What's on tomorrow?", "Tomorrow: dentist at 10:00."], "trimmed transcript is the user turn"),
                assert_context(fetched_data = "", voice_file_path = ""),
            ],
        ),
        scenario(
            name = "email_summary_searches_then_synthesizes",
            context = OWNER,
            stubs = [
                stub_sequence(S.planning, items = [plan("email_summary", query = "is:unread newer_than:1d"),
                                                   plan("answer", "2 unread: invoice from ACME, lunch from Bob.")]),
                stub_mcp("gmail", tool = "search_emails", result = {"text": "ID: 1 Subject: Invoice\nID: 2 Subject: Lunch?"}),
            ],
            steps = [say("summarize today's unread email")],
            expect = [
                assert_quiescent(S.listening),
                assert_invoked("gmail", tool = "search_emails", times = 1,
                               check = lambda call: call.args == {"query": "is:unread newer_than:1d", "maxResults": 10}),
                assert_invoked(S.planning, times = 2, label = "lookup pass + synthesis pass"),
                texts(["summarize today's unread email", "2 unread: invoice from ACME, lunch from Bob."], "summary replied"),
            ],
        ),
        scenario(
            name = "approved_reminder_uses_stamped_local_time",
            context = dict(OWNER, timezone = "Europe/Berlin"),
            stubs = [
                stub_cmd(S.stamping, stdout = "2026-12-03T09:00:00+0100\n"),
                plan("create_reminder", "Reminder set for 18:00.", title = "Call mom", start = "2026-12-04T18:00:00+01:00",
                     end = "2026-12-04T18:15:00+01:00", target = S.planning),
                stub_mcp("calendar", tool = "create-event", result = {"text": "Event created"}),
            ],
            steps = [say("remind me to call mom tomorrow at 6pm"), assert_state(S.awaiting_approval),
                     send_event(AssistantEvent.APPROVE)],
            expect = [
                assert_quiescent(S.listening),
                assert_invoked(S.stamping, check = lambda call: call.cmd[0] == "date" and call.env_keys == ["TZ"]),
                assert_context(now = "2026-12-03T09:00:00+01:00", pending = None, approved = False),
                assert_invoked("calendar", tool = "create-event", times = 1, check = lambda call: call.args == {
                    "calendarId": "primary", "summary": "Call mom", "start": "2026-12-04T18:00:00+01:00",
                    "end": "2026-12-04T18:15:00+01:00", "timeZone": "Europe/Berlin", "description": "Reminder from Telegram assistant"}),
                texts(["remind me to call mom tomorrow at 6pm", "Reminder set for 18:00."], "confirmation replied"),
            ],
        ),
        scenario(
            name = "rejected_email_makes_no_external_write",
            context = OWNER,
            stubs = [plan("send_email", "Sent.", to = "bob@example.org", subject = "Lunch", body = "Noon works.", target = S.planning)],
            steps = [say("email Bob that noon works"), assert_state(S.awaiting_approval), send_event(AssistantEvent.REJECT)],
            expect = [
                assert_quiescent(S.listening),
                assert_not_visited([S.calling_mcp, S.replying]),
                assert_invoked("gmail", tool = "send_email", times = 0),
                assert_context(pending = None, approval_md = "", messages = []),
            ],
        ),
        scenario(
            name = "cancel_clears_turn_and_next_turn_starts_clean",
            context = OWNER,
            stubs = [stub_sequence(S.planning, items = [
                plan("create_reminder", title = "Gym", start = "2026-12-03T18:00:00+00:00", end = "2026-12-03T19:00:00+00:00"),
                plan("answer", "Sure, what's up?"),
            ])],
            steps = [say("remind me about the gym"), assert_state(S.awaiting_approval), send_event(AssistantEvent.CANCEL),
                     assert_state(S.listening), send_event(AssistantEvent.APPROVE), say("hey")],
            expect = [
                assert_quiescent(S.listening),
                assert_invoked("calendar", tool = "create-event", times = 0),
                texts(["hey", "Sure, what's up?"], "cancelled turn left no history"),
                assert_context(pending = None, approved = False, approval_md = ""),
            ],
        ),
        scenario(
            name = "mcp_tool_error_routes_to_failed",
            context = OWNER,
            stubs = [
                plan("email_summary", query = "is:unread", target = S.planning),
                stub_mcp("gmail", tool = "search_emails", error = "MCP tool `search_emails` returned an error: invalid_grant"),
            ],
            steps = [say("any new mail?")],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.replying]),
                assert_context_where(lambda ctx: ctx.error != "", label = "MCP error captured"),
            ],
        ),
        scenario(
            name = "transcription_failure_routes_to_failed",
            context = OWNER,
            stubs = [
                stub_cmd(S.fetch_voice_path, stdout = "{\"ok\":true,\"result\":{\"file_path\":\"voice/file_4.oga\"}}"),
                stub_cmd(S.transcribe_voice, exit_code = 22, stderr = "curl: (22) The requested URL returned error: 401"),
            ],
            steps = [send_event(AssistantEvent.MESSAGE, {"voice_file_id": "AwACAgQ"})],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.planning, S.replying]),
                assert_context_where(lambda ctx: ctx.error != "", label = "exec error captured"),
            ],
        ),
    ],
)
