# Landing Page Conversion & Usability Audit

Fetches any public `http(s)` landing page and runs **three parallel structured LLM audits** — **Messaging & Value Prop**, **CTAs & Conversion Flow**, and **Trust & Friction** — then consolidates them into prioritized, page-grounded recommendations.

## Prerequisites
- Only an LLM API key matching `ctx.model` (default `gpt-6-luna` → `OPENAI_API_KEY`, or override via `--context`). No external SaaS accounts or OAuth required.

```bash
starness secrets set OPENAI_API_KEY
```

## Run
```bash
starness run -i catalog/marketing/landing-page-conversion-audit.star \
  --ui catalog/marketing/landing-page-conversion-audit.ui.json \
  --context '{"url": "https://starness.dev/"}'
```
