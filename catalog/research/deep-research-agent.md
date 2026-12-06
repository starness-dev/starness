# Setup: Deep Web Research Agent

## 1. Get API Keys
1. **Tavily API key**: Sign up at [app.tavily.com](https://app.tavily.com/) (free tier includes 1,000 searches/month) and copy your `tvly-...` key.
2. **LLM provider key**: Set the API key for `ctx.model` / `ctx.decision_model` (default `gpt-6-luna` → `OPENAI_API_KEY`, or override with Claude/Gemini via `--context`).

```bash
starness secrets set TAVILY_API_KEY
starness secrets set OPENAI_API_KEY
```

## 2. Run
```bash
starness run -i catalog/research/deep-research-agent.star \
  --ui catalog/research/deep-research-agent.ui.json
```
