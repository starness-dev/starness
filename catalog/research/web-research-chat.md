# Setup: Conversational Web Research Assistant

## 1. Get API Keys
1. **SerpApi key**: Sign up at [serpapi.com](https://serpapi.com/) (free tier includes 100 searches/month) and copy your API key from **Dashboard → Your Private API Key**.
2. **LLM provider key**: Set the API key matching `ctx.model` / `ctx.decision_model` (default `gpt-6-luna` → `OPENAI_API_KEY`).

```bash
starness secrets set SERPAPI_API_KEY
starness secrets set OPENAI_API_KEY
```

## 2. Run
```bash
starness run -i catalog/research/web-research-chat.star \
  --ui catalog/research/web-research-chat.ui.json
```
