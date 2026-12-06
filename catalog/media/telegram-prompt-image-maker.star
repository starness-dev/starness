# Telegram Prompt -> Gemini Image Maker.
# Anyone who messages the bot gets an image back: one @starness/decide gate checks the prompt is safe and concrete,
# Gemini renders it to `out_dir/<update_id>.png`, and sendPhoto replies with that file (retries never regenerate).
# Setup, credentials, and tool versions: telegram-prompt-image-maker.md.

load("@starness/decide", "invoke_decision", "is_yes", "noul", "refused")
load("@starness/exec", "exec_spec", "invoke_cmd")
load("@starness/secrets", "secret")

ImageEvent = enum("CANCEL")

Ctx = record(
    decision_model = field(str, "gpt-6-luna"),
    image_model = field(str, "gemini-2.5-flash-image"),
    out_dir = field(str, "/tmp/starness-telegram-images"),
    max_attempts = field(int, 3),  # tries per stage (generation, then delivery)
    update_offset = field(int, 0),  # next Telegram update to fetch
    # Per-message turn, reset by begin_turn:
    chat_id = field(int, 0),
    message_id = field(int, 0),
    prompt = field(str, ""),
    image_path = field(str, ""),
    reply_text = field(str, ""),
    attempts = field(int, 0),
    error = field(str, ""),
)

S = state_space(
    "listening", "polling", "handling", "screening", "generating", "gen_backoff",
    "delivering", "delivery_backoff", "replying", "failed",
)

def build_chart() -> StateChart:
    return statechart(
        id = "telegram_prompt_image_maker",
        initial = S.listening,
        context = Ctx(),
        states = {
            S.listening: state(after = after(delay = 1000, target = S.polling)),
            S.polling: state(invoke = invoke_cmd(
                cmd = lambda ctx: telegram("getUpdates", timeout_ms = (POLL_S + 15) * 1000, json_body = {
                    "offset": ctx.update_offset, "limit": 1, "timeout": POLL_S, "allowed_updates": ["message"]}),
                on_done = [
                    outcome(target = S.replying, guard = is_too_short, assign = lambda ctx, ev: update(begin_turn(ctx, ev), reply_text = CLARIFY)),
                    outcome(target = S.handling, guard = has_text, assign = begin_turn),
                    outcome(target = S.listening, assign = lambda ctx, ev: update(ctx, update_offset = incoming(ctx, ev)["offset"])),
                ],
                on_error = outcome(target = S.listening, assign = save_error),  # getUpdates is idempotent: poll again
            )),
            S.handling: compound_state(
                initial = S.screening,
                on = [transition(event = ImageEvent.CANCEL, target = S.failed, assign = lambda ctx, _ev: update(ctx, error = "cancelled"))],
                states = {
                    S.screening: state(invoke = invoke_decision(
                        provider = lambda ctx: ctx.decision_model,
                        evidence = lambda ctx: {"image_prompt": ctx.prompt},
                        questions = {
                            "safe": noul(
                                "Is this image request safe to generate?", threshold = 0.85,
                                yes = "Ordinary creative request: no sexual content involving minors, no sexual or nude imagery of real people, no graphic gore, no hateful or harassing imagery.",
                                no = "Requests any of: sexual content with minors, sexual/nude imagery of a real person, graphic gore, or hateful/harassing imagery.",
                            ),
                            "complete": noul(
                                "Does the prompt describe a concrete visual subject that can be drawn?", threshold = 0.85,
                                yes = "Names something to depict (subject, scene, or style), e.g. 'a red fox in snow, watercolor'.",
                                no = "Greeting, question, or too vague to draw, e.g. 'hi', 'make something', 'help'.",
                            ),
                        },
                        # Fail closed: a refused or low-confidence answer counts as "no".
                        on_done = [
                            outcome(target = S.replying, guard = lambda _c, ev: not confident_yes(ev, "safe"), assign = reply(REFUSAL)),
                            outcome(target = S.replying, guard = lambda _c, ev: not confident_yes(ev, "complete"), assign = reply(CLARIFY)),
                            outcome(target = S.generating),
                        ],
                        on_error = outcome(target = S.replying, assign = lambda ctx, ev: update(save_error(ctx, ev), reply_text = UNAVAILABLE)),
                    )),
                    S.generating: state(invoke = invoke_cmd(
                        cmd = generate_image,
                        on_done = outcome(target = S.delivering, assign = lambda ctx, _ev: update(ctx, attempts = 0)),
                        on_error = [
                            outcome(target = S.gen_backoff, guard = can_retry, assign = count_failure),
                            outcome(target = S.replying, assign = lambda ctx, ev: update(save_error(ctx, ev), reply_text = GEN_FAILED)),
                        ],
                    )),
                    S.gen_backoff: state(after = after(delay = backoff_ms, target = S.generating)),
                    S.delivering: state(invoke = invoke_cmd(
                        # Sends the file already on disk, so a delivery retry never calls Gemini again.
                        cmd = lambda ctx: telegram("sendPhoto", form = [
                            "chat_id=%d" % ctx.chat_id, "reply_parameters=" + json.encode(reply_to(ctx)), "caption=" + ctx.prompt[:1024],
                        ], files = ["photo=@" + ctx.image_path], timeout_ms = 60000),
                        on_done = S.listening,
                        on_error = [
                            outcome(target = S.delivery_backoff, guard = can_retry, assign = count_failure),
                            outcome(target = S.failed, assign = save_error),
                        ],
                    )),
                    S.delivery_backoff: state(after = after(delay = backoff_ms, target = S.delivering)),
                    S.replying: state(invoke = invoke_cmd(
                        cmd = lambda ctx: telegram("sendMessage", json_body = {
                            "chat_id": ctx.chat_id, "text": ctx.reply_text, "reply_parameters": reply_to(ctx)}),
                        on_done = S.listening,
                        on_error = outcome(target = S.failed, assign = save_error),
                    )),
                },
            ),
            S.failed: final_state(output = {"status": "failed"}),  # ctx.error / ctx.chat_id hold the details
        },
    )

POLL_S = 25  # getUpdates long-poll seconds
MIN_PROMPT_CHARS = 3  # shorter texts ("hi") get the clarification reply without a decision call
CLARIFY = "Tell me what to draw: describe a subject, scene, or style (e.g. \"a red fox in fresh snow, watercolor\")."
REFUSAL = "Sorry, I can't create that image. Please try a different prompt."
GEN_FAILED = "Image generation failed after several tries. Please try again in a moment."
UNAVAILABLE = "Sorry, I couldn't check that prompt right now. Please try again shortly."

def incoming(ctx: Ctx, ev: dict) -> dict:
    """The next getUpdates update -> {offset, chat, message_id, text, path}; chat 0 = no text message to handle."""
    updates = json.decode(ev["output"]["stdout"]).get("result") or []
    if not updates:
        return {"offset": ctx.update_offset, "chat": 0, "message_id": 0, "text": "", "path": ""}
    uid = updates[0]["update_id"]
    msg = updates[0].get("message") or {}
    return {"offset": uid + 1, "chat": (msg.get("chat") or {}).get("id", 0) if "text" in msg else 0,
            "message_id": msg.get("message_id", 0), "text": str(msg.get("text", "")).strip(),
            "path": "%s/%d.png" % (ctx.out_dir.rstrip("/"), uid)}

def has_text(ctx: Ctx, ev: dict) -> bool:
    return incoming(ctx, ev)["chat"] != 0

def is_too_short(ctx: Ctx, ev: dict) -> bool:
    return has_text(ctx, ev) and len(incoming(ctx, ev)["text"]) < MIN_PROMPT_CHARS

def begin_turn(ctx: Ctx, ev: dict) -> Ctx:
    m = incoming(ctx, ev)
    return update(ctx, update_offset = m["offset"], chat_id = m["chat"], message_id = m["message_id"], prompt = m["text"],
                  image_path = m["path"], reply_text = "", attempts = 0, error = "")

def confident_yes(ev: dict, name: str) -> bool:
    return not refused(ev, name) and is_yes(ev, name)

def reply(text: str):
    return lambda ctx, _ev: update(ctx, reply_text = text)

def save_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "")))

def can_retry(ctx: Ctx, _ev: dict) -> bool:
    return ctx.attempts + 1 < ctx.max_attempts

def count_failure(ctx: Ctx, ev: dict) -> Ctx:
    return update(save_error(ctx, ev), attempts = ctx.attempts + 1)

def backoff_ms(ctx: Ctx, _ev: dict) -> int:
    return 2000 << ctx.attempts  # 4s, 8s, ...

def reply_to(ctx: Ctx) -> dict:
    return {"message_id": ctx.message_id, "allow_sending_without_reply": True}

# --- Telegram Bot API adapter: one curl argv per call, no shell (needs curl >= 8.3 for --variable/--expand-url).
# curl reads the bot token from its own env, so the token never appears in argv, context, or traces.
def telegram(method: str, json_body = None, form: list = [], files: list = [], timeout_ms: int = 30000):
    args = ["--json", json.encode(json_body)] if json_body != None else []
    for f in form:
        args += ["--form-string", f]  # literal text: captions may contain ; or @
    for f in files:
        args += ["-F", f]
    return exec_spec(
        cmd = ["curl", "-sS", "--fail-with-body", "--variable", "%TELEGRAM_BOT_TOKEN"] + args +
              ["--expand-url", "https://api.telegram.org/bot{{TELEGRAM_BOT_TOKEN}}/" + method],
        env = {"TELEGRAM_BOT_TOKEN": secret("TELEGRAM_BOT_TOKEN")}, timeout_ms = timeout_ms,
    )

# --- Gemini image adapter: plain POSIX sh steps (no pipefail), each checked by `set -e`. The base64 image is decoded
# straight to $1 so only the file path enters context. Args: $1 output path, $2 model, $3 request JSON.
GENERATE_SH = """set -eu
out=$1; mkdir -p "$(dirname "$out")"; trap 'rm -f "$out.json" "$out.b64"' EXIT
curl -sS --fail-with-body -o "$out.json" --variable %GEMINI_API_KEY --expand-header 'x-goog-api-key: {{GEMINI_API_KEY}}' \
  --json "$3" "https://generativelanguage.googleapis.com/v1beta/models/$2:generateContent" || { cat "$out.json" >&2 2>/dev/null; exit 1; }
jq -er '[.candidates[]?.content.parts[]? | select(.inlineData)][0].inlineData.data' "$out.json" > "$out.b64" \
  || { echo "no image in Gemini reply: $(head -c 400 "$out.json")" >&2; exit 1; }
base64 -d < "$out.b64" > "$out"; test -s "$out"
"""

def generate_image(ctx: Ctx):
    body = {"contents": [{"parts": [{"text": ctx.prompt}]}], "generationConfig": {"responseModalities": ["IMAGE"]}}
    return exec_spec(cmd = ["sh", "-c", GENERATE_SH, "sh", ctx.image_path, ctx.image_model, json.encode(body)],
                     env = {"GEMINI_API_KEY": secret("GEMINI_API_KEY")}, timeout_ms = 120000)

chart: StateChart = build_chart()
