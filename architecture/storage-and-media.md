# Storage Split & Media Sniffing Architecture

This guide covers Starness's durable blob storage split, SHA-256 read verification, `BlobRef` placement, and library-backed MIME/media classification.

## Option A Storage Split

Raw attachment bytes and queryable metadata live in separate stores paired inside `ObjectBlobStore` (`crates/starness-runtime/src/blob_store.rs`):

- **Raw bytes**: `Arc<dyn object_store::ObjectStore>` (defaults to `object_store::memory::InMemory` for `:memory:` databases and `object_store::local::LocalFileSystem` rooted at `<db_parent>/<db_stem>.blobs` for file-backed SQLite databases). Custom backends (S3, GCS, Azure, etc.) plug in via `ServeOptions::object_store`.
- **Metadata index**: `InstanceStore` (`crates/starness-runtime/src/store.rs`), backed by `SqliteStore` by default, owns the `instance_blobs` table with a foreign key `ON DELETE CASCADE` referencing `instances (machine_id, instance_id)`.
- **Crash-safe delete outbox**: `pending_blob_deletes (object_key, queued_at_ms)` stores raw object keys awaiting reclamation after an instance purge commits.

### Scoping & Key Generation

Every blob operation is scoped by `(machine_id, instance_id)` so two machines sharing an `instance_id` never collide or purge each other's blobs. `build_object_key` sanitizes untrusted scope segments via `scoped_segment` (appending a 12-hex SHA-256 suffix whenever a segment contains non-identifier characters, `.`, or `..`) and appends a UUID v4 `blob_id`.

### Write Compensation & Read Verification

- **`put`**: sanitizes filenames (`sanitize_upload_filename`), sniffs MIME via `starness_ir::detect_mime`, computes SHA-256, writes raw bytes to `ObjectStore`, and inserts metadata into `InstanceStore`. If the metadata insert fails (for example, missing parent instance FK), `ObjectBlobStore::put` performs a compensating delete on `ObjectStore` before returning the error.
- **`list` / `metadata`**: read exclusively from `InstanceStore` with zero `ObjectStore` calls.
- **`get`**: fetches indexed metadata, reads raw bytes from `ObjectStore`, and verifies the payload's SHA-256 digest against `meta.blob_ref.sha256`. Any mismatch returns an error rather than serving corrupted bytes.
- **`drain_pending_deletes`**: reads up to 1,000 queued keys from `pending_blob_deletes`, deletes each from `ObjectStore` (treating `object_store::Error::NotFound` as success), and calls `ack_pending_blob_delete` only after deletion succeeds. Transient failures leave the key queued for retry.

## `BlobRef` Placement

`BlobRef` (`blob_id`, `sha256`, `name`, `mime`, `size`, optional `path`) lives in `crates/starness-runtime/src/blob_store.rs` rather than `starness-ir` so the IR crate stays decoupled from host storage representations. Over HTTP, `ObjectBlobStore` always leaves `path` as `None` (omitted from serialized JSON) so internal filesystem paths never leak to clients.

## Media Classification Stack (`crates/starness-ir/src/media.rs`)

`starness-ir::media` exposes `MediaKind` (`Empty`, `Json`, `Text`, `Binary`), `classify_content_type`, `infer_mime_from_filename`, and `detect_mime`. Detection uses maintained crates rather than hand-rolled signature tables:

- **`mime`**: parses and normalizes declared `Content-Type` headers (case-insensitive essence, suffixes like `+json` and `+xml`).
- **`mime_guess`**: infers canonical MIME from filename extension after stripping both `/` and `\` separators.
- **`infer`**: magic-byte sniffing that overrides missing, generic, or spoofed headers and extensions.
- **`content_inspector`**: distinguishes binary vs text payloads when no magic-byte signature matches.

### Key Preservation & Spoofing Rules

- **ZIP-based containers**: when `infer` detects `application/zip`, a more specific declared or extension MIME (`application/vnd.openxmlformats-officedocument.*`, `application/vnd.oasis.opendocument.*`, `application/epub+zip`, `application/java-archive`, `application/vnd.android.package-archive`, or any `*+zip`) is preserved.
- **XML/HTML/SVG markup**: when `infer` detects `text/xml`, `application/xml`, or `text/html`, a more specific declared or extension MIME (`*+xml`, `image/svg+xml`, `application/xhtml+xml`, `text/html`) is preserved.
- **Binary disguised as text**: when `content_inspector` classifies bytes as binary but the declared header or filename extension claims a text-like MIME (`MediaKind::Text | MediaKind::Json`), `detect_mime` downgrades the result to `application/octet-stream`.

## Runtime Decoding Invariants

- **`@starness/http` (`crates/starness-runtime/src/builtins/http.rs`)**: `decode_http_body` classifies the response via `classify_content_type` (falling back to `detect_mime` when missing/malformed). Empty bodies return `media_kind: "empty"` and `body: null`. JSON bodies decode strictly when `Content-Type` is JSON (or when an untyped UTF-8 body starts with `{`/`[` and parses as JSON). Text bodies stay strings. Binary bodies emit `body: null` and lossless `body_base64`. Output fields are `status`, `ok`, `headers`, `content_type`, `media_kind`, `body`, and optional `body_base64` (there is no `json` field).
- **`@starness/mcp` (`crates/starness-runtime/src/builtins/mcp.rs`)**: `normalize_mcp_call_result` preserves raw `content`, extracts non-text items into `media_parts`, preserves `structured_content` (`structuredContent`), and sets `data` to `structured_content` when non-null, parsed JSON when trimmed text starts with `{` or `[`, or the raw scalar string otherwise (so numeric/boolean/plain-text tool outputs are never silently coerced).
