# `starness serve` Security & Lifecycle Architecture

This guide documents the threat model, authentication hooks, CORS defaults, blob download hardening, and crash-safe purge lifecycle for `starness serve`.

## Threat Model & Defaults

`starness serve` is safe by default on loopback (`127.0.0.1`, `[::1]`, `localhost`) for local development and desktop use, and fails closed on remote binds:

- **Non-loopback bind guard**: `serve_charts_http` (and `run_serve` in the CLI before binding) refuses to start on any non-loopback address (as classified by `is_loopback_bind_addr`) unless either `ServeOptions::authenticator` is configured (`--auth-token` / `STARNESS_SERVE_TOKEN`) or `ServeOptions::allow_unauthenticated_remote` (`--insecure-no-auth`) is explicitly enabled for deployments behind a trusted reverse proxy or private network.
- **No tokens in URLs or logs**: Bearer tokens live inside `secrecy::SecretString`, are redacted in `Debug` output, and are never passed in query strings. `BearerTokenAuthenticator` compares SHA-256 digests of the expected and provided tokens via constant-time XOR-fold so neither timing nor length leaks.
- **No secret leakage on errors**: Storage and integrity errors during blob downloads are logged server-side and returned to clients as a generic `500 Internal Server Error` JSON payload (`{"error": "blob integrity or storage error"}`).

## Pluggable Authentication (`crates/starness-runtime/src/serve_auth.rs`)

Embedders implement `ServeAuthenticator` to enforce bearer auth, JWTs, mTLS proxy headers, or per-machine RBAC:

- `AuthAction`: `Read`, `DispatchEvent`, `UploadBlob`, `DownloadBlob`, `CancelInstance`, `PurgeInstance`, `InternalTimerTick`, `Reload`, `WriteSecret`, `Mcp`.
- `AuthRequest`: carries `method`, `path`, `action`, `machine_id`, `instance_id`, `authorization_header`, and lowercase request `headers`.
- `AuthError::Unauthorized` maps to `401 Unauthorized` with `WWW-Authenticate: Bearer realm="starness"`.
- `AuthError::Forbidden` maps to `403 Forbidden`.

### Route Access Matrix

- **Public allowlist (no auth)**: `OPTIONS` preflight, `GET /`, `GET /health` (returns only `{"ok": true}` to unauthenticated callers when an authenticator is configured), `GET /ui`, `GET /ui/*` (static Web Studio assets).
- **Protected API routes**: all `/statecharts*`, `/machines*`, `/trace`, `/internal/timers/tick`, `/mcp`, and `/statecharts/:statechart/mcp` routes—including `POST/GET .../files`, `GET .../files/:blob_id`, `POST .../events`, and `DELETE .../instances/:id`. Auth runs after header validation and before reading request bodies, so unauthenticated callers cannot enumerate statecharts or allocate 16 MiB bodies.
- **DNS rebinding guard**: default unauthenticated loopback binds also verify the `Host` header is loopback (`localhost`, `127.0.0.1`, or `[::1]`, rejecting mismatches with `403 Forbidden`), and startup verifies `listener.local_addr()` in addition to `options.bind_addr`.

## Tight CORS Defaults

`ServeOptions::cors_allowed_origins` (`--cors-origin`, repeatable) defaults to empty (same-origin only). No `Access-Control-Allow-Origin` header is emitted on any response (`OPTIONS`, JSON, text, bytes, SSE, or MCP) unless the request `Origin` matches an entry in `cors_allowed_origins` (or `"*"` was explicitly configured).

When an origin is allowed:
- For explicit allowlist matches, the server echoes `Access-Control-Allow-Origin: <origin>` and `Vary: Origin`. For `"*"`, the server returns literal `Access-Control-Allow-Origin: *` (never reflecting arbitrary `Origin`).
- `OPTIONS` preflight responses include `Authorization` in `Access-Control-Allow-Headers`, and actual MCP / file download responses emit `Access-Control-Expose-Headers`.

## File Download Hardening (`GET .../files/:blob_id`)

Blob downloads include defense-in-depth headers so uploaded HTML, SVG, or spoofed payloads cannot execute script in the `starness serve` origin:

- `Content-Disposition: attachment; filename="<sanitized>"`
- `ETag: "<sha256>"`
- `X-Content-Type-Options: nosniff`
- `Content-Security-Policy: default-src 'none'; sandbox`
- `Cache-Control: private, no-store`

On `ObjectBlobStore::get` error (including SHA-256 mismatch), the handler logs the full error server-side and responds with `500 {"error": "blob integrity or storage error"}`.

## Opt-In, Two-Step, Crash-Safe Purge

`DELETE /statecharts/:statechart/instances/:id?purge=true` enforces three layers of safety:

1. **Opt-in flag**: `ServeOptions::allow_purge` (`--allow-purge`) defaults to `false`; purge attempts return `403 Forbidden` without mutating state.
2. **Terminal state required**: if the instance is live (non-finalized) or stored with `!status.is_terminal()`, purge returns `409 Conflict` without stopping or modifying the running instance. Callers must cancel first (`DELETE .../instances/:id` or `POST .../cancel`).
3. **Atomic outbox & startup sweep**:
   - `InstanceStore::purge_instance_and_queue_blob_deletes` runs inside a single SQLite transaction: verifies the instance exists, selects every `instance_blobs.object_key`, inserts them into `pending_blob_deletes` (`INSERT OR IGNORE`), deletes the `instances` row (cascading `instance_blobs`, `trace_events`, and `instance_usage`), and commits.
   - The handler then performs a best-effort `blob_store.drain_pending_deletes().await`.
   - If the process crashes or `ObjectStore::delete` fails transiently, the key stays in `pending_blob_deletes` and is automatically reclaimed by the startup sweep in `serve_charts_http`.

## Web Studio Auth (`ui/src/api.ts`, `ui/src/App.tsx`)

The embedded Web Studio stores bearer tokens exclusively in `sessionStorage`, sends `Authorization: Bearer <token>` on all `fetch` calls, and never puts tokens in URL query strings. On HTTP `401`, `UnauthorizedError` triggers an inline token unlock banner in `App.tsx`. When authenticated, `subscribeInstanceTrace` streams SSE via `fetch` + `ReadableStream` rather than native `EventSource` so the `Authorization` header can be attached.
