# Telegram Prompt -> Gemini Image Maker: setup

Companion to [`telegram-prompt-image-maker.star`](telegram-prompt-image-maker.star).

Anyone who sends the bot a text message gets an image back as a reply to that message. One `@starness/decide` call
checks that the prompt is safe and describes something concrete to draw. Unsafe prompts get a refusal. Vague prompts,
and texts shorter than 3 characters, get a request for clarification. Gemini then renders the image to
`out_dir/<update_id>.png`, and `sendPhoto` uploads that file. If delivery fails, it is retried with the same file and
never regenerated. Generation and delivery each try up to `max_attempts` times (default 3), with 4 s, 8 s, ... backoff.

Tools you need: `curl` >= 8.3 (for `--variable` / `--expand-url`), `jq`, `base64`, a POSIX `sh` (dash, bash, and
macOS `/bin/sh` all work; no `pipefail` or bash-only features), and `starness`.

## 1. Credentials

| Variable | Where from | Used for |
| :--- | :--- | :--- |
| `TELEGRAM_BOT_TOKEN` | [@BotFather](https://t.me/BotFather) `/newbot` | `getUpdates`, `sendMessage`, `sendPhoto` |
| `GEMINI_API_KEY` | [Google AI Studio](https://aistudio.google.com/apikey) | `generateContent` with `responseModalities: ["IMAGE"]` |
| `OPENAI_API_KEY` | OpenAI | The decision gate's default `decision_model` (`gpt-6-luna`) |

To use only a Gemini key, set `decision_model` to a Gemini model. The decision gate resolves its key from the
provider it infers from that model name.

curl reads the two secrets from its own environment (`--variable %NAME`). They never appear in argv, context, or
traces. The image is decoded straight to disk, so only its file path enters context, not megabytes of base64.

## 2. Run

Ingress is native `getUpdates` long-polling, so you don't need a webhook. Remove any webhook on the bot first
(`curl "https://api.telegram.org/bot$TELEGRAM_BOT_TOKEN/deleteWebhook"`) and stop any other `getUpdates` consumer.

```bash
export TELEGRAM_BOT_TOKEN=123456:ABC... GEMINI_API_KEY=... OPENAI_API_KEY=sk-...
starness run catalog/media/telegram-prompt-image-maker.star --trace - \
  --context '{"out_dir": "/tmp/tg-images", "image_model": "gemini-2.5-flash-image"}'
```

To keep retries and the update offset durable across restarts, host it with
`starness serve --db images.sqlite`.

| Context field | Default | Meaning |
| :--- | :--- | :--- |
| `decision_model` | `gpt-6-luna` | Model for the safety/completeness gate |
| `image_model` | `gemini-2.5-flash-image` | Gemini image model |
| `out_dir` | `/tmp/starness-telegram-images` | Where generated images are saved |
| `max_attempts` | `3` | Tries per stage (generation, then delivery) |

## 3. Tests

```bash
starness test catalog/media/telegram-prompt-image-maker_test.star
```

The offline suite stubs every subprocess. It asserts the exact Gemini request and the `sendPhoto` form fields
(chat id, reply target, caption, and file). It does not run the generate script itself. To smoke-test that script on
your shell, put a fake `curl` first on `PATH` that writes a fixture Gemini reply to its `-o` path. Then run the
`GENERATE_SH` text as `sh -c "$GENERATE_SH" sh out/1.png gemini-2.5-flash-image '{}'`. A reply with an `inlineData`
part should decode to `out/1.png`. A text-only reply should exit 1 with `no image in Gemini reply: ...`.
