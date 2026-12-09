#!/usr/bin/env bash
set -euo pipefail

# Fetches https://models.dev/api.json?type=all and extracts a compact pricing + capability snapshot
# into crates/starness-runtime/data/models.dev.json.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_FILE="$REPO_ROOT/crates/starness-runtime/data/models.dev.json"
TMP_RAW="$(mktemp)"
TMP_OUT="$(mktemp)"
trap 'rm -f "$TMP_RAW" "$TMP_OUT"' EXIT

mkdir -p "$(dirname "$OUT_FILE")"
curl -fsSL "https://models.dev/api.json?type=all" -o "$TMP_RAW"

NOW_UNIX="$(date +%s)"
jq -c --argjson now "$NOW_UNIX" '
  [
    "anthropic", "openai", "google", "deepseek", "xai", "openrouter",
    "cloudflare-workers-ai", "cloudflare-ai-gateway", "mistral", "cohere",
    "groq", "togetherai", "fireworks-ai", "amazon-bedrock", "google-vertex",
    "ollama", "azure", "perplexity", "vercel", "typesafe"
  ] as $rich_providers |
{
  generated_at_unix: $now,
  providers: (
    to_entries
    | map(
        .key as $p
        | (($rich_providers | index($p)) != null) as $is_rich
        | (.value.models // {})
        | to_entries
        | map(
            select(
              (.value.cost != null and (.value.cost.input != null or .value.cost.output != null))
              or (.value.type == "decision")
            )
            | {
                key: .key,
                value: (
                  {
                    input: (.value.cost.input // 0),
                    output: (.value.cost.output // 0)
                  }
                  + (if .value.cost.cache_read != null then { cache_read: .value.cost.cache_read } else {} end)
                  + (if .value.cost.cache_write != null then { cache_write: .value.cost.cache_write } else {} end)
                  + (if (.value.type != null and .value.type != "" and .value.type != "chat") then { type: .value.type } else {} end)
                  + (if $is_rich then
                      (if (.value.release_date != null and .value.release_date != "") then { release_date: .value.release_date } else {} end)
                      + (if (.value.status != null and .value.status != "") then { status: .value.status } else {} end)
                      + (if .value.tool_call == true then { tool_call: true } else {} end)
                      + (if .value.structured_output == true then { structured_output: true } else {} end)
                      + (if .value.reasoning == true then { reasoning: true } else {} end)
                      + (if ((.value.modalities.input // []) | length > 0 and . != ["text"]) then { input_modalities: .value.modalities.input } else {} end)
                      + (if .value.limit.context != null then { context_limit: .value.limit.context } else {} end)
                      + (if .value.limit.output != null then { output_limit: .value.limit.output } else {} end)
                    else {} end)
                )
              }
          )
        | select(length > 0)
        | { key: $p, value: from_entries }
      )
    | from_entries
  )
}' "$TMP_RAW" > "$TMP_OUT"

mv "$TMP_OUT" "$OUT_FILE"
COUNT="$(jq '[.providers[] | length] | add' "$OUT_FILE")"
PROVIDERS="$(jq '.providers | length' "$OUT_FILE")"
SIZE="$(wc -c < "$OUT_FILE" | tr -d ' ')"
echo "Wrote $OUT_FILE ($PROVIDERS providers, $COUNT priced models, ${SIZE} bytes)"
