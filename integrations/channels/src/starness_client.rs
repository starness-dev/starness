//! Async HTTP + SSE client for `starness serve`.

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Returned by [`StarnessClient::stream_trace_since`] when the server responds with `404 Not Found`
/// (the instance was purged or no longer exists).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceNotFoundError {
    pub instance_id: String,
}

impl fmt::Display for InstanceNotFoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "instance `{}` not found on starness serve", self.instance_id)
    }
}

impl std::error::Error for InstanceNotFoundError {}

/// Thin HTTP/SSE client for a running `starness serve` daemon.
#[derive(Debug, Clone)]
pub struct StarnessClient {
    base_url: String,
    auth_token: Option<String>,
    http: reqwest::Client,
}

/// Subset of `starness serve`'s `TraceRecord` wire format used by the bridge.
#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Serialize)]
struct CreateInstanceBody<'a> {
    id: &'a str,
    idempotent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<&'a Value>,
}

impl StarnessClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_auth_token(base_url, None)
    }

    pub fn with_auth_token(base_url: impl Into<String>, auth_token: Option<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let auth_token = auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Self {
            base_url,
            auth_token,
            http: reqwest::Client::new(),
        }
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.auth_token.as_deref() {
            Some(token) => req.bearer_auth(token),
            None => req,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Check `GET /health` on the target `starness serve` instance.
    pub async fn health(&self) -> Result<Value> {
        let url = format!("{}/health", self.base_url);
        let resp = self
            .http
            .get(&url)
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

    /// Create or reuse an instance (`POST /machines/:machine/instances` with `idempotent = true`).
    pub async fn ensure_instance(
        &self,
        machine: &str,
        instance_id: &str,
        initial_context: Option<&Value>,
    ) -> Result<Value> {
        let url = format!("{}/machines/{machine}/instances", self.base_url);
        let body = CreateInstanceBody {
            id: instance_id,
            idempotent: true,
            context: initial_context,
        };
        let resp = self
            .apply_auth(self.http.post(&url).json(&body))
            .send()
            .await
            .with_context(|| format!("POST `{url}` failed"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("ensure_instance `{instance_id}` failed ({status}): {text}");
        }
        resp.json()
            .await
            .context("invalid JSON from POST /instances")
    }

    /// Fetch an instance snapshot (`GET /machines/:machine/instances/:id`).
    /// Returns `Ok(None)` when the server responds with `404 Not Found`.
    pub async fn get_instance(&self, machine: &str, instance_id: &str) -> Result<Option<Value>> {
        let url = format!(
            "{}/machines/{machine}/instances/{instance_id}",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.get(&url))
            .send()
            .await
            .with_context(|| format!("GET `{url}` failed"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("get_instance `{instance_id}` failed ({status}): {text}");
        }
        let body = resp
            .json()
            .await
            .context("invalid JSON from GET /instances/:id")?;
        Ok(Some(body))
    }

    /// Dispatch an event to an instance (`POST /machines/:machine/instances/:id/events`).
    pub async fn send_event(
        &self,
        machine: &str,
        instance_id: &str,
        event: &Value,
    ) -> Result<Value> {
        let url = format!(
            "{}/machines/{machine}/instances/{instance_id}/events",
            self.base_url
        );
        let resp = self
            .apply_auth(self.http.post(&url).json(event))
            .send()
            .await
            .with_context(|| format!("POST `{url}` failed"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("send_event to `{instance_id}` failed ({status}): {text}");
        }
        resp.json()
            .await
            .context("invalid JSON from POST /events")
    }

    /// Subscribe to `GET /machines/:machine/instances/:id/trace` (SSE) and forward parsed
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

    /// Subscribe to `GET /machines/:machine/instances/:id/trace?after=<after_seq>` (SSE)
    /// with `Last-Event-ID: <after_seq>`, parsing `id:` and `seq` frames cleanly and skipping
    /// any boundary event with `seq <= after_seq`.
    pub async fn stream_trace_since(
        &self,
        machine: &str,
        instance_id: &str,
        since_seq: u64,
        tx: mpsc::Sender<TraceMessage>,
        cancel: CancellationToken,
    ) -> Result<()> {
        let url = format!(
            "{}/machines/{machine}/instances/{instance_id}/trace?after={since_seq}",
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

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(anyhow::Error::new(InstanceNotFoundError {
                instance_id: instance_id.to_string(),
            }));
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("SSE trace subscription for `{instance_id}` failed ({status}): {text}");
        }

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut data_lines: Vec<String> = Vec::new();
        let mut event_id: Option<u64> = None;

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
                    buf.push_str(&String::from_utf8_lossy(&bytes));

                    while let Some(pos) = buf.find('\n') {
                        let line = buf[..pos].trim_end_matches('\r').to_string();
                        buf.drain(..=pos);

                        if line.is_empty() {
                            if !data_lines.is_empty() {
                                let payload = data_lines.join("\n");
                                data_lines.clear();
                                let sse_id = event_id.take();
                                if let Ok(mut record) = serde_json::from_str::<TraceMessage>(&payload) {
                                    if record.seq == 0
                                        && let Some(id) = sse_id
                                    {
                                        record.seq = id;
                                    }
                                    if record.seq > 0 && record.seq <= since_seq {
                                        continue;
                                    }
                                    if tx.send(record).await.is_err() {
                                        return Ok(());
                                    }
                                }
                            } else {
                                event_id = None;
                            }
                        } else if let Some(id_raw) = line.strip_prefix("id:") {
                            event_id = id_raw.trim().parse::<u64>().ok();
                        } else if let Some(data) = line.strip_prefix("data:") {
                            data_lines.push(data.trim_start().to_string());
                        }
                    }
                }
            }
        }

        Ok(())
    }
}
