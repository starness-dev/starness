//! Per-turn streaming loopback credential proxy for `@starness/acp` gateway routing.
//!
//! Security boundary: external agent CLIs (`claude`, `codex`, `gemini`, `opencode`) need an API key in their
//! environment to talk to an AI gateway, but exposing `STARNESS_AI_GATEWAY_TOKEN` directly to
//! untrusted child processes would let a prompt-injected tool exfiltrate the workspace's gateway
//! token. Instead, the daemon binds an ephemeral `127.0.0.1:0` proxy for the duration of the turn,
//! hands the child a per-turn random placeholder token (`starness_turn_<hex>`), validates that
//! placeholder on every request so other local processes cannot piggyback on the port, swaps it
//! for the real `STARNESS_AI_GATEWAY_TOKEN`, attaches `X-Starness-*` attribution headers, and
//! streams the upstream HTTP/SSE response back chunk by chunk.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::TryStreamExt;
use http::header::{AUTHORIZATION, CONNECTION, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body::Frame;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use secrecy::{ExposeSecret, SecretString};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::exec_ctx::ExecCtx;

const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");
const X_GOOG_API_KEY: HeaderName = HeaderName::from_static("x-goog-api-key");

/// Active per-turn loopback credential proxy. Aborts its listener and all in-flight connection
/// tasks immediately on drop so neither ports nor background tasks leak after an ACP turn ends.
pub struct GatewayCredentialProxyGuard {
    base_url: String,
    turn_token: SecretString,
    accept_handle: JoinHandle<()>,
    connections: Arc<Mutex<JoinSet<()>>>,
}

impl GatewayCredentialProxyGuard {
    /// Spawns a streaming loopback proxy forwarding authenticated requests to `upstream_base_url`
    /// with `real_gateway_token` and `X-Starness-{Machine,Run-Id,State}` attribution headers.
    pub async fn spawn(
        upstream_base_url: &str,
        real_gateway_token: SecretString,
        exec: &ExecCtx,
    ) -> anyhow::Result<Self> {
        let upstream_base = upstream_base_url.trim().trim_end_matches('/').to_owned();
        if upstream_base.is_empty() {
            anyhow::bail!("gateway proxy requires a non-empty upstream base URL");
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_addr = listener.local_addr()?;
        let base_url = format!("http://127.0.0.1:{}", local_addr.port());
        let turn_token = SecretString::from(format!("starness_turn_{}", Uuid::new_v4().simple()));

        let mut attribution_headers = HashMap::new();
        if let Some(machine) = exec.machine_id()
            && !machine.is_empty()
        {
            attribution_headers.insert("x-starness-machine".to_owned(), machine.to_owned());
        }
        if let Some(run_id) = exec.instance_id()
            && !run_id.is_empty()
        {
            attribution_headers.insert("x-starness-run-id".to_owned(), run_id.to_owned());
        }
        if let Some(meta) = exec.invoke_meta()
            && !meta.state.is_empty()
        {
            attribution_headers.insert("x-starness-state".to_owned(), meta.state.clone());
        }

        let state = Arc::new(ProxyState {
            client: reqwest::Client::new(),
            upstream_base,
            turn_token: turn_token.clone(),
            real_gateway_token,
            attribution_headers,
        });

        let connections = Arc::new(Mutex::new(JoinSet::new()));
        let accept_connections = Arc::clone(&connections);

        let accept_handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state);
                let io = TokioIo::new(stream);
                let mut set = accept_connections
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Reap finished connection tasks opportunistically so long-running turns do not
                // accumulate completed handles.
                while set.try_join_next().is_some() {}
                set.spawn(async move {
                    // Disable HTTP/1.1 keep-alive so pooled upstream/client sockets never linger
                    // past the turn lifetime.
                    let _ = http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(
                            io,
                            service_fn(move |req| {
                                let state = Arc::clone(&state);
                                async move { Ok::<_, Infallible>(proxy_request(state, req).await) }
                            }),
                        )
                        .await;
                });
            }
        });

        Ok(Self {
            base_url,
            turn_token,
            accept_handle,
            connections,
        })
    }

    /// Loopback base URL (`http://127.0.0.1:<port>`) handed to child CLI builders.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Ephemeral per-turn placeholder token handed to the child CLI instead of the real gateway
    /// credential.
    pub fn turn_token(&self) -> &SecretString {
        &self.turn_token
    }
}

impl Drop for GatewayCredentialProxyGuard {
    fn drop(&mut self) {
        self.accept_handle.abort();
        let mut set = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.abort_all();
    }
}

struct ProxyState {
    client: reqwest::Client,
    upstream_base: String,
    turn_token: SecretString,
    real_gateway_token: SecretString,
    attribution_headers: HashMap<String, String>,
}

#[derive(Default)]
struct MatchedAuth {
    saw_x_api_key: bool,
    saw_authorization: bool,
    saw_x_goog_api_key: bool,
    saw_query_key: bool,
}

impl MatchedAuth {
    fn any(&self) -> bool {
        self.saw_x_api_key
            || self.saw_authorization
            || self.saw_x_goog_api_key
            || self.saw_query_key
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_hop_by_hop_header(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

fn text_response(status: StatusCode, msg: &'static str) -> Response<BoxBody<Bytes, io::Error>> {
    let body = Full::new(Bytes::from_static(msg.as_bytes()))
        .map_err(|never| match never {})
        .boxed();
    Response::builder()
        .status(status)
        .header(CONNECTION, HeaderValue::from_static("close"))
        .body(body)
        .expect("static response builds")
}

/// Validates and strips `?key=<turn_token>` from the query string if present, returning the
/// cleaned query string (without leading `?`) and whether `key` matched `expected_token`.
fn strip_and_match_query_key(query: Option<&str>, expected_token: &str) -> (Option<String>, bool) {
    let Some(raw) = query else {
        return (None, false);
    };
    let mut kept = Vec::new();
    let mut matched = false;
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=')
            && k == "key"
            && constant_time_eq(v.as_bytes(), expected_token.as_bytes())
        {
            matched = true;
            continue;
        }
        kept.push(pair);
    }
    if kept.is_empty() {
        (None, matched)
    } else {
        (Some(kept.join("&")), matched)
    }
}

async fn proxy_request(
    state: Arc<ProxyState>,
    req: Request<Incoming>,
) -> Response<BoxBody<Bytes, io::Error>> {
    let (parts, incoming_body) = req.into_parts();
    let expected = state.turn_token.expose_secret();

    let mut auth = MatchedAuth::default();
    if let Some(val) = parts.headers.get(&X_API_KEY).and_then(|v| v.to_str().ok())
        && constant_time_eq(val.trim().as_bytes(), expected.as_bytes())
    {
        auth.saw_x_api_key = true;
    }
    if let Some(val) = parts
        .headers
        .get(&X_GOOG_API_KEY)
        .and_then(|v| v.to_str().ok())
        && constant_time_eq(val.trim().as_bytes(), expected.as_bytes())
    {
        auth.saw_x_goog_api_key = true;
    }
    if let Some(val) = parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let candidate = val
            .trim()
            .strip_prefix("Bearer ")
            .or_else(|| val.trim().strip_prefix("bearer "))
            .unwrap_or(val.trim());
        if constant_time_eq(candidate.as_bytes(), expected.as_bytes()) {
            auth.saw_authorization = true;
        }
    }

    let path = parts.uri.path();
    let (clean_query, query_matched) = strip_and_match_query_key(parts.uri.query(), expected);
    auth.saw_query_key = query_matched;

    if !auth.any() {
        return text_response(StatusCode::UNAUTHORIZED, "missing or invalid turn token");
    }

    let upstream_url = match clean_query {
        Some(q) => format!("{}{path}?{q}", state.upstream_base),
        None => format!("{}{path}", state.upstream_base),
    };

    let method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return text_response(StatusCode::BAD_REQUEST, "unsupported HTTP method"),
    };

    let body_bytes = match incoming_body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => return text_response(StatusCode::BAD_REQUEST, "failed to read request body"),
    };

    let mut upstream_req = state.client.request(method, &upstream_url);
    for (name, value) in &parts.headers {
        let lower = name.as_str().to_ascii_lowercase();
        if is_hop_by_hop_header(&lower)
            || lower == "authorization"
            || lower == "x-api-key"
            || lower == "x-goog-api-key"
            || lower.starts_with("x-starness-")
        {
            continue;
        }
        upstream_req = upstream_req.header(name, value);
    }

    let real_token = state.real_gateway_token.expose_secret();
    if auth.saw_x_api_key {
        upstream_req = upstream_req.header(&X_API_KEY, real_token);
    }
    if auth.saw_x_goog_api_key || auth.saw_query_key {
        upstream_req = upstream_req.header(&X_GOOG_API_KEY, real_token);
    }
    if auth.saw_authorization || (!auth.saw_x_api_key && !auth.saw_x_goog_api_key) {
        upstream_req = upstream_req.header(AUTHORIZATION, format!("Bearer {real_token}"));
    }

    for (name, value) in &state.attribution_headers {
        upstream_req = upstream_req.header(name.as_str(), value.as_str());
    }

    if !body_bytes.is_empty() {
        upstream_req = upstream_req.body(body_bytes);
    }

    let upstream_resp = match upstream_req.send().await {
        Ok(resp) => resp,
        Err(_) => return text_response(StatusCode::BAD_GATEWAY, "upstream gateway request failed"),
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder()
        .status(status)
        .header(CONNECTION, HeaderValue::from_static("close"));
    for (name, value) in upstream_resp.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if is_hop_by_hop_header(&lower) {
            continue;
        }
        builder = builder.header(name, value);
    }

    // Stream upstream chunks directly to the child CLI so SSE responses flush token by token
    // without buffering the entire turn in memory.
    let stream = upstream_resp
        .bytes_stream()
        .map_ok(Frame::data)
        .map_err(|err| io::Error::other(err.to_string()));
    let body = StreamBody::new(stream).boxed();

    builder
        .body(body)
        .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "response build error"))
}
