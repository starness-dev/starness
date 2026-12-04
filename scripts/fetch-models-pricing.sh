#!/usr/bin/env bash
set -euo pipefail

# Fetches https://models.dev/api.json and extracts a compact pricing-only snapshot
# into crates/starness-runtime/data/models.dev.json.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_FILE="$REPO_ROOT/crates/starness-runtime/data/models.dev.json"
TMP_RAW="$(mktemp)"
TMP_OUT="$(mktemp)"
trap 'rm -f "$TMP_RAW" "$TMP_OUT"' EXIT

mkdir -p "$(dirname "$OUT_FILE")"
curl -fsSL "https://models.dev/api.json" -o "$TMP_RAW"

NOW_UNIX="$(date +%s)"
jq -c --argjson now "$NOW_UNIX" '{
  generated_at_unix: $now,
  providers: (
    to_entries
    | map(
        .key as $p
        | (.value.models // {})
        | to_entries
        | map(
            select(.value.cost != null and (.value.cost.input != null or .value.cost.output != null))
            | {
                key: .key,
                value: (
                  {
                    input: (.value.cost.input // 0),
                    output: (.value.cost.output // 0)
                  }
                  + (if .value.cost.cache_read != null then { cache_read: .value.cost.cache_read } else {} end)
                  + (if .value.cost.cache_write != null then { cache_write: .value.cost.cache_write } else {} end)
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
