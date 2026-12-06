# Summarize a Webpage and Its Linked Reading

Fetches a public `http(s)` webpage (with exponential-backoff retries), extracts its main text and same-topic links, fetches up to `max_links` follow-up pages concurrently, screens for prompt injection with `@starness/decide`, and composes a concise, source-grounded reading digest.

## Prerequisites
- Only an LLM API key matching `ctx.model` / `ctx.decision_model` (default `gpt-6-luna` → `OPENAI_API_KEY`, or override via `--context`). No external SaaS accounts or OAuth required.

```bash
starness secrets set OPENAI_API_KEY
```

## Run
```bash
starness run -i catalog/content/webpage-digest.star \
  --ui catalog/content/webpage-digest.ui.json \
  --context '{"url": "https://starness.dev/getting-started/why-statecharts/"}'
```
