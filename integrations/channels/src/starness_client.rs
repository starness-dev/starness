//! Async HTTP + SSE client for `starness serve`.

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const UNARY_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Returned by [`StarnessClient::stream_trace_since`] when the server responds with `404 Not Found`
/// (the instance was purged or no longer exists).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceNotFoundError {
    /// Identifier of the missing Starness instance.
    pub instance_id: String,
}

impl fmt::Display for InstanceNotFoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "instance `{}` not found on starness serve",
            self.instance_id
        )
    }
}

impl std::error::Error for InstanceNotFoundError {}

/// Returned when `starness serve` rejects a request with `401 Unauthorized` or `403 Forbidden`.
///
/// Callers should treat this as non-retryable until credentials are updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError {
    /// HTTP status code (`401` or `403`).
    pub status: u16,
    /// Response body or diagnostic detail returned by the server.
    pub detail: String,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "starness serve rejected credentials ({}): {}",
            self.status, self.detail
        )
    }
}

impl std::error::Error for AuthError {}

/// Thin HTTP/SSE client for a running `starness serve` daemon.
#[derive(Clone)]
pub struct StarnessClient {
    base_url: String,
    auth_token: Option<SecretString>,
    http: reqwest::Client,
}

impl fmt::Debug for StarnessClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StarnessClient")
            .field("base_url", &self.base_url)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Subset of `starness serve`'s `TraceRecord` wire format used by the bridge.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TraceMessage {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub context: Value,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub output: Value,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub chunk: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    /// Event name when `kind == "event_emitted"`.
    #[serde(default)]
    pub event: Option<String>,
    /// Event payload when `kind == "event_emitted"`.
    #[serde(default)]
    pub payload: Value,
}

/// Incremental, byte-buffered Server-Sent Events decoder for `starness serve` trace streams.
///
/// Buffers raw bytes up to `\n` before UTF-8 decoding so multi-byte characters (such as emojis)
/// split across TCP chunks never corrupt into replacement characters. Strips at most one leading
/// space after `data:` per the WHATWG SSE specification, ignores `id:` lines containing NUL, and
/// skips boundary frames with `0 < seq <= since_seq`.
#[derive(Debug, Clone)]
pub struct SseFrameDecoder {
    since_seq: u64,
    raw_buf: Vec<u8>,
    data_lines: Vec<String>,
    event_id: Option<u64>,
}

impl SseFrameDecoder {
    /// Create a decoder that filters out boundary frames with `0 < seq <= since_seq`.
    pub fn new(since_seq: u64) -> Self {
        Self {
            since_seq,
            raw_buf: Vec::new(),
            data_lines: Vec::new(),
            event_id: None,
        }
    }

    /// Feed an arbitrary slice of bytes from the HTTP response body and return all complete
    /// [`TraceMessage`] records parsed so far.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<TraceMessage> {
        self.raw_buf.extend_from_slice(chunk);
        let mut out = Vec::new();

        while let Some(pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes = self.raw_buf.drain(..=pos).collect::<Vec<u8>>();
            // Drop trailing `\n` and optional preceding `\r`.
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(rec) = self.process_line(&line) {
                out.push(rec);
            }
        }
        out
    }

    /// Flush any buffered trailing line or incomplete blank-line-terminated event on stream EOF.
    pub fn finish(&mut self) -> Vec<TraceMessage> {
        let mut out = Vec::new();
        if !self.raw_buf.is_empty() {
            if self.raw_buf.last() == Some(&b'\r') {
                self.raw_buf.pop();
            }
            let remaining = std::mem::take(&mut self.raw_buf);
            let line = String::from_utf8_lossy(&remaining);
            if let Some(rec) = self.process_line(&line) {
                out.push(rec);
            }
        }
        if let Some(rec) = self.flush_event() {
            out.push(rec);
        }
        out
    }

    fn process_line(&mut self, line: &str) -> Option<TraceMessage> {
        if line.is_empty() {
            return self.flush_event();
        }
        if line.starts_with(':') {
            return None;
        }
        if let Some(id_raw) = line.strip_prefix("id:") {
            let val = id_raw.strip_prefix(' ').unwrap_or(id_raw).trim();
            if !val.contains('\0') {
                self.event_id = val.parse::<u64>().ok();
            }
        } else if let Some(data) = line.strip_prefix("data:") {
            let val = data.strip_prefix(' ').unwrap_or(data);
            self.data_lines.push(val.to_string());
        }
        None
    }

    fn flush_event(&mut self) -> Option<TraceMessage> {
        if self.data_lines.is_empty() {
            self.event_id = None;
            return None;
        }
        let payload = self.data_lines.join("\n");
        self.data_lines.clear();
        let sse_id = self.event_id.take();
        let mut record = serde_json::from_str::<TraceMessage>(&payload).ok()?;
        if record.seq == 0
            && let Some(id) = sse_id
        {
            record.seq = id;
        }
        if record.seq > 0 && record.seq <= self.since_seq {
            return None;
        }
        Some(record)
    }
}

fn validate_path_segment(label: &str, value: &str) -> Result<()> {
    if value.is_empty() || value == "." || value == ".." {
        bail!("invalid {label} `{value}`: must be a non-empty single path segment");
    }
    if value.bytes().any(|b| {
        matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%' | 0..=0x1f | 0x7f)
    }) {
        bail!("invalid {label} `{value}`: contains forbidden URL path characters");
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct CreateInstanceBody<'a> {
    id: &'a str,
    idempotent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<&'a Value>,
}

impl StarnessClient {
    /// Construct an unauthenticated client for `base_url`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_auth_token(base_url, None)
    }

    /// Construct a client for `base_url` with an optional bearer token.
    ///
    /// Empty or whitespace-only tokens are treated as `None`. The token is stored in a
    /// [`SecretString`] and redacted in [`fmt::Debug`].
    pub fn with_auth_token(base_url: impl Into<String>, auth_token: Option<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let auth_token = auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .map(|t| SecretString::new(t.into()));
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url,
            auth_token,
            http,
        }
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.auth_token.as_ref() {
            Some(token) => req.bearer_auth(token.expose_secret()),
            None => req,
        }
    }

    /// Return the normalized base URL (without trailing slash).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Check `GET /health` on the target `starness serve` instance.
    pub async fn health(&self) -> Result<Value> {
        let url = format!("{}/health", self.base_url);
        let resp = self
            .apply_auth(self.http.get(&url))
            .timeout(UNARY_REQUEST_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("failed connecting to starness serve at `{url}`"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("starness serve health check failed ({status}): {body}");
        }
        resp.json().await.context("invalid JSON from /health")
    }

    /// Create or reuse an instance (`POST /statecharts/:machine/instances` with `idempotent = true`).
    pub async fn ensure_instance(
        &self,
        machine: &str,
        instance_id: &str,
        initial_context: Option<&Value>,
    ) -> Result<Value> {
        validate_path_segment("machine", machine)?;
        validate_path_segment("instance_id", instance_id)?;
        let url = format!("{}/statecharts/{machine}/instances", self.base_url);
        let body = CreateInstanceBody {
            id: instance_id,
            idempotent: true,
            context: initial_context,
        };
        let resp = self
            .apply_auth(self.http.post(&url).timeout(UNARY_REQUEST_TIMEOUT).json(&body))
            .send()
            .await
            .with_context(|| format!("POST `{url}` failed"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            let detail = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(AuthError {
                status: status.as_u16(),
                detail,
            }));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("ensure_instance `{instance_id}` failed ({status}): {text}");
        }
        resp.json()
            .await
            .context("invalid JSON from POST /instances")
    }

    /// Fetch an instance snapshot (`GET /statecharts/:machine/instances/:id`).
    ///
    /// Returns `Ok(None)` when the server responds with `404 Not Found`, `Err(AuthError)` on
    /// `401`/`403`, and `Err` on other non-2xx or transport errors.
    pub async fn get_instance(&self, machine: &str, instance_id: &str) -> Result<Option<Value>> {
        validate_path_segment("machine", machine)?;
        validate_path_segment("instance_id", instance_id)?;
        let url = format!(
            "{}/statecharts/{machine}/instances/{instance_id}",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.get(&url).timeout(UNARY_REQUEST_TIMEOUT))
            .send()
            .await
            .with_context(|| format!("GET `{url}` failed"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            let detail = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(AuthError {
                status: status.as_u16(),
                detail,
            }));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("get_instance `{instance_id}` failed ({status}): {text}");
        }
        let body = resp
            .json()
            .await
            .context("invalid JSON from GET /instances/:id")?;
        Ok(Some(body))
    }

    /// Dispatch an event to an instance (`POST /statecharts/:machine/instances/:id/events`).
    pub async fn send_event(
        &self,
        machine: &str,
        instance_id: &str,
        event: &Value,
    ) -> Result<Value> {
        validate_path_segment("machine", machine)?;
        validate_path_segment("instance_id", instance_id)?;
        let url = format!(
            "{}/statecharts/{machine}/instances/{instance_id}/events",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.post(&url).timeout(UNARY_REQUEST_TIMEOUT).json(event))
            .send()
            .await
            .with_context(|| format!("POST `{url}` failed"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            let detail = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(AuthError {
                status: status.as_u16(),
                detail,
            }));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("send_event to `{instance_id}` failed ({status}): {text}");
        }
        resp.json()
            .await
            .context("invalid JSON from POST /events")
    }

    /// Subscribe to `GET /statecharts/:machine/instances/:id/trace` (SSE) and forward parsed
    /// [`TraceMessage`] records into `tx` until the stream closes or `cancel` fires.
    pub async fn stream_trace(
        &self,
        machine: &str,
        instance_id: &str,
        tx: mpsc::Sender<TraceMessage>,
        cancel: CancellationToken,
    ) -> Result<()> {
        self.stream_trace_since(machine, instance_id, 0, tx, cancel)
            .await
    }

    /// Subscribe to `GET /statecharts/:machine/instances/:id/trace?after=<after_seq>` (SSE)
    /// with `Last-Event-ID: <after_seq>`, decoding UTF-8 safely across chunk boundaries and
    /// skipping any boundary event with `0 < seq <= after_seq`.
    ///
    /// Returns [`InstanceNotFoundError`] on `404` and [`AuthError`] on `401`/`403`.
    pub async fn stream_trace_since(
        &self,
        machine: &str,
        instance_id: &str,
        since_seq: u64,
        tx: mpsc::Sender<TraceMessage>,
        cancel: CancellationToken,
    ) -> Result<()> {
        validate_path_segment("machine", machine)?;
        validate_path_segment("instance_id", instance_id)?;
        let url = format!(
            "{}/statecharts/{machine}/instances/{instance_id}/trace?after={since_seq}",
            self.base_url
        );
        let mut req = self
            .apply_auth(self.http.get(&url))
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if since_seq > 0 {
            req = req.header("Last-Event-ID", since_seq.to_string());
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("GET `{url}` failed"))?;

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(anyhow::Error::new(InstanceNotFoundError {
                instance_id: instance_id.to_string(),
            }));
        }
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            let detail = resp.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(AuthError {
                status: status.as_u16(),
                detail,
            }));
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("SSE trace subscription for `{instance_id}` failed ({status}): {text}");
        }

        let mut stream = resp.bytes_stream();
        let mut decoder = SseFrameDecoder::new(since_seq);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Ok(());
                }
                next = stream.next() => {
                    let Some(chunk) = next else {
                        break;
                    };
                    let bytes = chunk.context("error reading SSE chunk")?;
                    for record in decoder.push_bytes(&bytes) {
                        if tx.send(record).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            }
        }

        for record in decoder.finish() {
            if tx.send(record).await.is_err() {
                return Ok(());
            }
        }

        Ok(())
    }
}
