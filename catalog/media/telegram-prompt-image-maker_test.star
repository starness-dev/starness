# Offline tests for `telegram-prompt-image-maker.star`.
#   starness test catalog/media/telegram-prompt-image-maker_test.star

load("telegram-prompt-image-maker.star", "CLARIFY", "GEN_FAILED", "ImageEvent", "REFUSAL", "S", "UNAVAILABLE", "chart")
load(
    "@starness/test",
    "advance_time",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_output",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_cmd",
    "stub_decision",
    "stub_sequence",
    "suite",
)

CTX = {"out_dir": "/tmp/imgs/"}
PROMPT = "a red fox in fresh snow, watercolor"
OK = stub_cmd(stdout = "{\"ok\":true}")
IDLE = stub_cmd(stdout = "{\"ok\":true,\"result\":[]}")
CURL_502 = stub_cmd(exit_code = 22, stderr = "curl: (22) 502 Bad Gateway")

def tg_update(update_id, text, chat_id = 42, message_id = 7):
    return stub_cmd(stdout = json.encode({"ok": True, "result": [
        {"update_id": update_id, "message": {"message_id": message_id, "chat": {"id": chat_id}, "text": text}}]}))

def poll(*items):
    return stub_sequence(S.polling, items = list(items) + [IDLE], repeat_last = True)

def gate(safe = "yes", complete = "yes", safe_prob = 0.97, complete_refused = False):
    return stub_decision(S.screening, answers = {"safe": decision_answer(safe, prob = safe_prob),
                                                 "complete": decision_answer(complete, prob = 0.95, refused = complete_refused)})

def replied(text):
    return [assert_invoked(S.replying, times = 1), assert_invoked(S.generating, times = 0), assert_context(reply_text = text)]

def form(call, name):
    """Value of a curl --form-string/-F field in a recorded Telegram call."""
    return [a for a in call.cmd if a.startswith(name + "=")][0][len(name) + 1:]

def is_gemini_request(call):
    body = json.decode(call.cmd[6])
    return (call.cmd[:2] == ["sh", "-c"] and call.cmd[4:6] == ["/tmp/imgs/100.png", "gemini-2.5-flash-image"] and
            body["contents"][0]["parts"][0]["text"] == PROMPT and body["generationConfig"]["responseModalities"] == ["IMAGE"] and
            call.env_keys == ["GEMINI_API_KEY"])

def is_photo_reply(call):
    return (call.cmd[-1] == "https://api.telegram.org/bot{{TELEGRAM_BOT_TOKEN}}/sendPhoto" and call.env_keys == ["TELEGRAM_BOT_TOKEN"] and
            form(call, "chat_id") == "42" and form(call, "photo") == "@/tmp/imgs/100.png" and form(call, "caption") == PROMPT and
            json.decode(form(call, "reply_parameters"))["message_id"] == 7)

tests = suite(
    machine = chart,
    stubs = [stub_cmd(S.replying, stdout = "{\"ok\":true}"), stub_cmd(S.delivering, stdout = "{\"ok\":true}")],
    scenarios = [
        scenario(
            name = "valid_prompt_returns_image_to_requesting_chat",
            context = CTX,
            stubs = [poll(tg_update(100, PROMPT)), gate(), stub_cmd(S.generating)],
            steps = [advance_time("1s")],
            expect = [
                assert_visited([S.polling, S.screening, S.generating, S.delivering, S.listening]),
                assert_invoked(S.generating, times = 1, check = is_gemini_request, label = "Gemini request built from ctx"),
                assert_invoked(S.delivering, times = 1, check = is_photo_reply, label = "sendPhoto replies to message 7 in chat 42"),
                assert_not_visited([S.replying]),
                assert_context(update_offset = 101, chat_id = 42, image_path = "/tmp/imgs/100.png", reply_text = "", error = ""),
            ],
        ),
        scenario(
            name = "idle_non_text_and_failed_polls_only_advance_offset",
            context = CTX,
            stubs = [poll(
                IDLE,
                stub_cmd(stdout = json.encode({"ok": True, "result": [{"update_id": 50, "message": {"message_id": 1, "chat": {"id": 42}, "sticker": {}}}]})),
                stub_cmd(exit_code = 7, stderr = "curl: (7) Failed to connect"),
            )],
            steps = [advance_time("1s"), advance_time("1s"), advance_time("1s")],
            expect = [
                assert_invoked(S.polling, times = 3),
                assert_not_visited([S.handling, S.replying]),
                assert_quiescent(S.listening),
                assert_context(update_offset = 51, chat_id = 0),
                assert_context_where(lambda ctx: "Failed to connect" in ctx.error, label = "poll error captured"),
            ],
        ),
        scenario(
            name = "each_message_starts_a_fresh_turn",
            context = CTX,
            stubs = [poll(tg_update(8, "hi"), tg_update(9, PROMPT, chat_id = 77, message_id = 3)), gate(), stub_cmd(S.generating)],
            steps = [advance_time("1s"), assert_state(S.listening), advance_time("1s")],
            expect = [
                assert_invoked(S.replying, times = 1),
                assert_invoked(S.delivering, times = 1, check = lambda call: form(call, "chat_id") == "77"),
                assert_context(update_offset = 10, chat_id = 77, message_id = 3, prompt = PROMPT, reply_text = "",
                               image_path = "/tmp/imgs/9.png", attempts = 0),
            ],
        ),
        scenario(
            name = "unsafe_prompt_gets_refusal_without_generation",
            context = CTX,
            stubs = [poll(tg_update(5, "nude photo of a famous actress")), gate(safe = "no")],
            steps = [advance_time("1s")],
            expect = [assert_quiescent(S.listening)] + replied(REFUSAL),
        ),
        scenario(
            name = "low_confidence_safety_answer_fails_closed",
            context = CTX,
            stubs = [poll(tg_update(5, PROMPT)), gate(safe_prob = 0.6)],
            steps = [advance_time("1s")],
            expect = replied(REFUSAL),
        ),
        scenario(
            name = "vague_or_refused_completeness_asks_for_clarification",
            context = CTX,
            stubs = [poll(tg_update(6, "make something cool")), gate(complete_refused = True)],
            steps = [advance_time("1s")],
            expect = [assert_invoked(S.replying, times = 1, check = lambda call: json.decode(call.cmd[call.cmd.index("--json") + 1])["text"] == CLARIFY)] +
                     replied(CLARIFY),
        ),
        scenario(
            name = "too_short_prompt_skips_the_decision_call",
            context = CTX,
            stubs = [poll(tg_update(8, "hi"))],
            steps = [advance_time("1s")],
            expect = [assert_invoked(S.screening, times = 0), assert_context(update_offset = 9, message_id = 7)] + replied(CLARIFY),
        ),
        scenario(
            name = "decision_error_tells_user_to_retry",
            context = CTX,
            stubs = [poll(tg_update(11, PROMPT)), stub_decision(S.screening, error = "decision provider timeout")],
            steps = [advance_time("1s")],
            expect = [assert_context_where(lambda ctx: "decision provider timeout" in ctx.error, label = "decision error captured")] + replied(UNAVAILABLE),
        ),
        scenario(
            name = "sendphoto_failure_retries_without_regenerating",
            context = CTX,
            stubs = [poll(tg_update(100, PROMPT)), gate(), stub_cmd(S.generating), stub_sequence(S.delivering, items = [CURL_502, OK])],
            steps = [advance_time("1s"), assert_state(S.delivery_backoff), advance_time("4s")],
            expect = [
                assert_visited([S.generating, S.delivering, S.delivery_backoff, S.delivering, S.listening]),
                assert_invoked(S.generating, times = 1),
                assert_invoked(S.delivering, times = 2, check = is_photo_reply, label = "retry resends the same file"),
            ],
        ),
        scenario(
            name = "delivery_exhaustion_fails_with_error",
            context = dict(CTX, max_attempts = 2),
            stubs = [poll(tg_update(100, PROMPT)), gate(), stub_cmd(S.generating), stub_sequence(S.delivering, items = [CURL_502], repeat_last = True)],
            steps = [advance_time("1s"), advance_time("4s")],
            expect = [
                assert_terminal(S.failed),
                assert_output({"status": "failed"}),
                assert_invoked(S.generating, times = 1),
                assert_invoked(S.delivering, times = 2),
                assert_context_where(lambda ctx: "502" in ctx.error and ctx.chat_id == 42, label = "delivery error captured"),
            ],
        ),
        scenario(
            name = "generation_exhausts_retries_then_apologizes",
            context = dict(CTX, max_attempts = 2),
            stubs = [poll(tg_update(9, PROMPT)), gate(), stub_cmd(S.generating, exit_code = 1, stderr = "no image in Gemini reply")],
            steps = [advance_time("1s"), advance_time("4s")],
            expect = [
                assert_invoked(S.generating, times = 2),
                assert_invoked(S.delivering, times = 0),
                assert_invoked(S.replying, times = 1),
                assert_context(reply_text = GEN_FAILED),
                assert_context_where(lambda ctx: "no image in Gemini reply" in ctx.error, label = "generation error captured"),
            ],
        ),
        scenario(
            name = "reply_failure_fails_with_error",
            context = CTX,
            stubs = [poll(tg_update(8, "hi")), stub_cmd(S.replying, exit_code = 22, stderr = "curl: (22) 403 Forbidden: bot was blocked")],
            steps = [advance_time("1s")],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "bot was blocked" in ctx.error, label = "reply error captured")],
        ),
        scenario(
            name = "cancel_during_generation_backoff_fails",
            context = CTX,
            stubs = [poll(tg_update(10, PROMPT)), gate(), stub_cmd(S.generating, exit_code = 22, stderr = "curl: (22) 503")],
            steps = [advance_time("1s"), assert_state(S.gen_backoff), send_event(ImageEvent.CANCEL)],
            expect = [assert_terminal(S.failed), assert_context(error = "cancelled", chat_id = 42, attempts = 1)],
        ),
    ],
)
