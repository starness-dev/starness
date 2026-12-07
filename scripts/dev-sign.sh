#!/usr/bin/env bash
# Codesigns local macOS dev binaries with your Developer ID (or Apple Development)
# certificate so macOS Keychain does not re-prompt after every rebuild.
#
# Usage:
#   ./scripts/dev-sign.sh                        # signs any built starness & starness-channels binaries
#   ./scripts/dev-sign.sh path/to/bin [...]      # signs specific binaries
#   APPLE_SIGNING_IDENTITY="..." ./scripts/dev-sign.sh

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "dev-sign.sh is only needed on macOS (skipping)." >&2
  exit 0
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

resolve_identity() {
  if [[ -n "${APPLE_SIGNING_IDENTITY:-}" ]]; then
    echo "$APPLE_SIGNING_IDENTITY"
    return 0
  fi

  local identities
  identities="$(security find-identity -v -p codesigning 2>/dev/null || true)"

  local dev_id
  dev_id="$(printf '%s\n' "$identities" | sed -n 's/.*"\(Developer ID Application: [^"]*\)".*/\1/p' | head -n 1)"
  if [[ -n "$dev_id" ]]; then
    echo "$dev_id"
    return 0
  fi

  local apple_dev
  apple_dev="$(printf '%s\n' "$identities" | sed -n 's/.*"\(Apple Development: [^"]*\)".*/\1/p' | head -n 1)"
  if [[ -n "$apple_dev" ]]; then
    echo "$apple_dev"
    return 0
  fi

  echo "error: no Developer ID Application or Apple Development signing identity found." >&2
  echo "Set APPLE_SIGNING_IDENTITY or install a signing certificate in your login keychain." >&2
  exit 1
}

IDENTITY="$(resolve_identity)"

TARGETS=()
if [[ $# -gt 0 ]]; then
  TARGETS=("$@")
else
  CANDIDATES=(
    "$REPO_ROOT/target/debug/starness"
    "$REPO_ROOT/target/release/starness"
    "$REPO_ROOT/integrations/channels/target/debug/starness-channels"
    "$REPO_ROOT/integrations/channels/target/release/starness-channels"
  )
  for bin in "${CANDIDATES[@]}"; do
    if [[ -f "$bin" ]]; then
      TARGETS+=("$bin")
    fi
  done
fi

if [[ ${#TARGETS[@]} -eq 0 ]]; then
  echo "No built binaries found to sign. Build with cargo first or pass binary paths explicitly." >&2
  exit 1
fi

echo "Signing ${#TARGETS[@]} binary(s) with: $IDENTITY"
for bin in "${TARGETS[@]}"; do
  if [[ ! -f "$bin" ]]; then
    echo "error: binary not found: $bin" >&2
    exit 1
  fi
  codesign --force --options runtime --timestamp --sign "$IDENTITY" "$bin"
  codesign --verify --verbose=2 "$bin" 2>&1 | sed 's/^/  /'
done
