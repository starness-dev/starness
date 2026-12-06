# Setup: Stock Snapshot and News-Sentiment Brief

## Prerequisites
- `curl` and [`yq`](https://github.com/mikefarah/yq) on your `PATH` (e.g., `brew install yq`).

## 1. Get API Keys
1. **Twelve Data API key**: Create a free account at [twelvedata.com](https://twelvedata.com/) and copy your API key from the dashboard.
2. **Resend API key**: Sign up at [resend.com](https://resend.com/), verify a sender address/domain, and create an API key under **API Keys**.
3. **LLM provider key**: Set the API key matching `ctx.model` / `ctx.decision_model` (default `gpt-6-luna` → `OPENAI_API_KEY`).

```bash
starness secrets set TWELVEDATA_API_KEY
starness secrets set RESEND_API_KEY
starness secrets set OPENAI_API_KEY
```

## 2. Run
```bash
starness run catalog/finance/market-stock-brief.star \
  --context '{
    "symbols": ["AAPL", "MSFT", "NVDA"],
    "from_email": "briefs@yourdomain.com",
    "to_email": "you@yourdomain.com"
  }'
```
