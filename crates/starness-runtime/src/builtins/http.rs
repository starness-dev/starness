//! Built-in `@starness/http` async HTTP driver backed by `reqwest` + `rustls`.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine as _;
use reqwest::{Client, Method};
use secrecy::ExposeSecret;
use serde_json::{Map, Value, json};
use starness_ir::{MediaKind, classify_content_type, detect_mime};

use crate::builtins::secrets::{
    SecretScrubber, resolve_secret_string_map, resolve_secret_template, resolve_secrets_in_value,
};
use crate::exec_ctx::ExecCtx;
use crate::trace::ProgressKind;

fn shared_http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .user_agent("starness-http/0.1")
            .build()
            .expect("failed to initialize reqwest HTTP client")
    })
}

/// Executes an `HttpRequest` JSON specification resolved from `@starness/http`.
pub async fn execute_http_request(
    exec: &ExecCtx,
    _ctx: Value,
    input: Value,
) -> anyhow::Result<Value> {
    let mut scrubber = SecretScrubber::with_exec(exec);
    let res = execute_http_request_inner(exec, &input, &mut scrubber).await;
    scrubber.scrub_outcome(res)
}

async fn execute_http_request_inner(
    exec: &ExecCtx,
    input: &Value,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<Value> {
    let obj = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("`@starness/http` input must be an HttpRequest object"))?;

    let raw_url = obj
        .get("url")
        .ok_or_else(|| anyhow::anyhow!("HttpRequest missing field `url`"))?;
    let (resolved_url, display_url) = resolve_secret_template(raw_url, "url", scrubber)?;

    let method_str = obj.get("method").and_then(Value::as_str).unwrap_or("GET");
    let method = Method::from_bytes(method_str.as_bytes())
        .with_context(|| format!("invalid HTTP method `{method_str}`"))?;

    let timeout_ms = obj
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(30_000);
    if timeout_ms == 0 {
        bail!("HttpRequest `timeout_ms` must be > 0");
    }

    let resolved_headers =
        resolve_secret_string_map(obj.get("headers").and_then(Value::as_object), scrubber)?;
    let resolved_query =
        resolve_secret_string_map(obj.get("query").and_then(Value::as_object), scrubber)?;

    let mut req_url = reqwest::Url::parse(resolved_url.expose_secret())
        .with_context(|| format!("invalid HTTP URL `{display_url}`"))?;
    if !resolved_query.is_empty() {
        let mut qp = req_url.query_pairs_mut();
        for (k, v) in &resolved_query {
            qp.append_pair(k.as_str(), v.expose_secret());
        }
    }

    let mut req = shared_http_client()
        .request(method, req_url)
        .timeout(Duration::from_millis(timeout_ms));

    for (k, val_str) in &resolved_headers {
        req = req.header(k.as_str(), val_str.expose_secret());
    }

    let json_payload = match obj.get("json").filter(|v| !v.is_null()) {
        Some(raw_json) => Some(resolve_secrets_in_value(raw_json, scrubber)?),
        None => None,
    };
    let raw_body = match obj.get("body").filter(|v| !v.is_null()) {
        Some(b) => Some(resolve_secret_template(b, "body", scrubber)?.0),
        None => None,
    };

    if let Some(j) = &json_payload {
        req = req.json(j);
    } else if let Some(b) = raw_body {
        req = req.body(b.expose_secret().to_owned());
    }

    exec.report_progress(ProgressKind::Http, format!("{method_str} {display_url}"));

    let response = req
        .send()
        .await
        .with_context(|| format!("HTTP request to `{display_url}` failed"))?;

    let status = response.status().as_u16();
    let ok = response.status().is_success();

    let mut resp_headers = Map::new();
    for (name, val) in response.headers() {
        if let Ok(s) = val.to_str() {
            resp_headers.insert(name.as_str().to_owned(), Value::String(s.to_owned()));
        }
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let bytes = read_response_bytes_capped(response, DEFAULT_MAX_HTTP_RESPONSE_BYTES).await?;

    exec.report_progress(
        ProgressKind::Http,
        format!("{method_str} {display_url} -> {status} ({} bytes)", bytes.len()),
    );

    let (media_kind, body_val, body_base64) =
        decode_http_body(&bytes, content_type.as_deref());

    let mut out = json!({
        "status": status,
        "ok": ok,
        "headers": resp_headers,
        "content_type": content_type,
        "media_kind": media_kind.as_str(),
        "body": body_val,
    });
    if let Some(b64) = body_base64
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("body_base64".to_owned(), Value::String(b64));
    }
    Ok(out)
}

const DEFAULT_MAX_HTTP_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

async fn read_response_bytes_capped(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        bail!("HTTP response body ({len} bytes) exceeds limit of {max_bytes} bytes");
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed reading HTTP response body")?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            bail!("HTTP response body exceeds limit of {max_bytes} bytes");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn encode_binary(bytes: &[u8]) -> (MediaKind, Value, Option<String>) {
    (
        MediaKind::Binary,
        Value::Null,
        Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
    )
}

fn decode_text_or_binary(bytes: &[u8]) -> (MediaKind, Value, Option<String>) {
    match String::from_utf8(bytes.to_vec()) {
        Ok(text) => (MediaKind::Text, Value::String(text), None),
        Err(_) => encode_binary(bytes),
    }
}

fn decode_http_body(bytes: &[u8], content_type: Option<&str>) -> (MediaKind, Value, Option<String>) {
    if bytes.is_empty() {
        return (MediaKind::Empty, Value::Null, None);
    }

    match classify_content_type(content_type) {
        Some(MediaKind::Json) => match serde_json::from_slice::<Value>(bytes) {
            Ok(val) => (MediaKind::Json, val, None),
            Err(_) => decode_text_or_binary(bytes),
        },
        Some(MediaKind::Text) => {
            let sniffed = detect_mime(None, content_type, bytes);
            if matches!(classify_content_type(Some(&sniffed)), Some(MediaKind::Binary))
                || bytes.contains(&0)
            {
                encode_binary(bytes)
            } else {
                decode_text_or_binary(bytes)
            }
        }
        Some(MediaKind::Binary) => encode_binary(bytes),
        Some(MediaKind::Empty) | None => {
            let sniffed = detect_mime(None, content_type, bytes);
            match classify_content_type(Some(&sniffed)) {
                Some(MediaKind::Binary) => encode_binary(bytes),
                Some(MediaKind::Json) => match serde_json::from_slice::<Value>(bytes) {
                    Ok(val) => (MediaKind::Json, val, None),
                    Err(_) => decode_text_or_binary(bytes),
                },
                Some(MediaKind::Text) | Some(MediaKind::Empty) | None => {
                    match String::from_utf8(bytes.to_vec()) {
                        Ok(text) => {
                            let trimmed = text.trim();
                            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                                && let Ok(val) = serde_json::from_str::<Value>(trimmed)
                            {
                                (MediaKind::Json, val, None)
                            } else {
                                (MediaKind::Text, Value::String(text), None)
                            }
                        }
                        Err(_) => encode_binary(bytes),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::exec_ctx::InvokeMeta;
    use crate::trace::TraceHub;

    #[tokio::test]
    async fn url_embedded_secret_and_echoed_body_are_scrubbed_from_ok_err_and_trace() {
        let secret_val = "tg_bot_secret_5544332211";
        let secret_file = std::env::temp_dir().join(format!(
            "starness_http_secret_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&secret_file, secret_val).unwrap();
        let secret_desc = json!({
            "$starness_secret": {
                "source": "file",
                "name": secret_file.to_string_lossy(),
                "prefix": "",
                "optional": false
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]);
            let body = serde_json::json!({ "echo": req_text }).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let hub = Arc::new(TraceHub::new("http_scrub_test", std::collections::HashMap::new()));
        let exec = ExecCtx::new(
            Some(Arc::clone(&hub)),
            Some(InvokeMeta {
                invoke_id: "inv_http".to_owned(),
                state: "fetch".to_owned(),
                src: "__starness_builtin_http__".to_owned(),
                ordinal: 0,
                branch_name: None,
            }),
        );
        let ok_input = json!({
            "method": "POST",
            "url": [format!("http://{addr}/bot"), secret_desc.clone(), "/send"],
            "query": { "tok": secret_desc.clone() },
            "body": ["token=", secret_desc.clone()],
            "timeout_ms": 5000
        });
        exec.started(&ok_input);
        let ok_res = execute_http_request(&exec, Value::Null, ok_input).await;
        exec.finished(
            ok_res.as_ref().map_err(|e| format!("{e:#}")),
            std::time::Instant::now(),
        );
        let _ = server.await;
        let ok_val = ok_res.expect("echo http ok");
        let ok_str = serde_json::to_string(&ok_val).unwrap();
        assert!(!ok_str.contains(secret_val), "leaked in Ok: {ok_str}");
        assert!(ok_str.contains("<secret:"), "{ok_str}");

        let trace_str = serde_json::to_string(&hub.history()).unwrap();
        assert!(!trace_str.contains(secret_val), "leaked in TraceEvents: {trace_str}");
        assert!(trace_str.contains("<secret:"), "{trace_str}");

        // Force an error by connecting to an unbound port with the secret embedded in the URL.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let err_input = json!({
            "method": "GET",
            "url": [format!("http://{closed_addr}/bot"), secret_desc, "/fail"],
            "timeout_ms": 2000
        });
        let err = execute_http_request(&exec, Value::Null, err_input)
            .await
            .expect_err("expected connect error");
        let err_str = format!("{err:#}");
        assert!(!err_str.contains(secret_val), "leaked in Err: {err_str}");
        assert!(err_str.contains("<secret:"), "{err_str}");

        let _ = std::fs::remove_file(&secret_file);
    }

    #[tokio::test]
    async fn query_and_body_secret_templates_send_real_secret_on_wire_and_scrub_all_traces() {
        let query_secret = "q_real_secret_99887766";
        let body_secret = "b_real_secret_44332211";
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let q_file = std::env::temp_dir().join(format!(
            "starness_http_q_{}_{nanos}.txt",
            std::process::id()
        ));
        let b_file = std::env::temp_dir().join(format!(
            "starness_http_b_{}_{nanos}.txt",
            std::process::id()
        ));
        std::fs::write(&q_file, query_secret).unwrap();
        std::fs::write(&b_file, body_secret).unwrap();

        let q_desc = json!({
            "$starness_secret": {
                "source": "file",
                "name": q_file.to_string_lossy(),
                "prefix": "",
                "optional": false
            }
        });
        let b_desc = json!({
            "$starness_secret": {
                "source": "file",
                "name": b_file.to_string_lossy(),
                "prefix": "",
                "optional": false
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (wire_tx, wire_rx) = tokio::sync::oneshot::channel::<String>();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = serde_json::json!({ "echoed": req_text }).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            let _ = wire_tx.send(req_text);
        });

        let hub = Arc::new(TraceHub::new("http_qb_scrub", std::collections::HashMap::new()));
        let exec = ExecCtx::new(
            Some(Arc::clone(&hub)),
            Some(InvokeMeta {
                invoke_id: "inv_qb".to_owned(),
                state: "send".to_owned(),
                src: "__starness_builtin_http__".to_owned(),
                ordinal: 0,
                branch_name: None,
            }),
        );
        let ok_input = json!({
            "method": "POST",
            "url": format!("http://{addr}/submit"),
            "query": { "api_key": q_desc.clone() },
            "body": ["payload=", b_desc.clone()],
            "timeout_ms": 5000
        });
        exec.started(&ok_input);
        let ok_res = execute_http_request(&exec, Value::Null, ok_input).await;
        exec.report_progress(
            crate::trace::ProgressKind::Log,
            format!("debug query={query_secret} body={body_secret}"),
        );
        exec.finished(
            ok_res.as_ref().map_err(|e| format!("{e:#}")),
            std::time::Instant::now(),
        );
        let _ = server.await;

        // 1. Real secrets MUST appear on the HTTP wire.
        let wire = wire_rx.await.expect("wire capture");
        assert!(
            wire.contains(query_secret),
            "query secret missing on wire: {wire}"
        );
        assert!(
            wire.contains(body_secret),
            "body secret missing on wire: {wire}"
        );

        // 2. Ok return value MUST be scrubbed.
        let ok_str = serde_json::to_string(&ok_res.expect("http ok")).unwrap();
        assert!(!ok_str.contains(query_secret), "query secret leaked in Ok: {ok_str}");
        assert!(!ok_str.contains(body_secret), "body secret leaked in Ok: {ok_str}");
        assert!(ok_str.contains("<secret:"), "expected redaction marker in Ok: {ok_str}");

        // 3. ServiceStarted, ServiceProgress, and ServiceFinished MUST all be scrubbed.
        let history = hub.history();
        assert!(history.iter().any(|r| matches!(r.event, crate::trace::TraceEvent::ServiceStarted { .. })));
        assert!(history.iter().any(|r| matches!(r.event, crate::trace::TraceEvent::ServiceProgress { .. })));
        assert!(history.iter().any(|r| matches!(r.event, crate::trace::TraceEvent::ServiceFinished { .. })));
        for rec in &history {
            let s = serde_json::to_string(rec).unwrap();
            assert!(!s.contains(query_secret), "query secret leaked in trace seq {}: {s}", rec.seq);
            assert!(!s.contains(body_secret), "body secret leaked in trace seq {}: {s}", rec.seq);
        }

        // 4. Err path with query/body secrets MUST also be scrubbed.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let err_input = json!({
            "method": "POST",
            "url": format!("http://{closed_addr}/fail"),
            "query": { "api_key": q_desc },
            "body": ["payload=", b_desc],
            "timeout_ms": 2000
        });
        let err = execute_http_request(&exec, Value::Null, err_input)
            .await
            .expect_err("expected connect failure");
        let err_str = format!("{err:#}");
        assert!(!err_str.contains(query_secret), "query secret leaked in Err: {err_str}");
        assert!(!err_str.contains(body_secret), "body secret leaked in Err: {err_str}");

        let _ = std::fs::remove_file(&q_file);
        let _ = std::fs::remove_file(&b_file);
    }

    async fn serve_once(content_type: Option<&'static str>, raw_body: Vec<u8>) -> Value {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let ct_header = content_type
                .map(|ct| format!("Content-Type: {ct}\r\n"))
                .unwrap_or_default();
            let head = format!(
                "HTTP/1.1 200 OK\r\n{ct_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
                raw_body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&raw_body).await.unwrap();
        });
        let exec = ExecCtx::new(None, None);
        let input = json!({
            "method": "GET",
            "url": format!("http://{addr}/item"),
            "timeout_ms": 5000
        });
        let resp = execute_http_request(&exec, Value::Null, input)
            .await
            .expect("http response ok");
        let _ = server.await;
        resp
    }

    #[tokio::test]
    async fn text_plain_scalars_are_not_coerced_to_json_primitives() {
        for raw in ["123", "true", "null"] {
            let resp = serve_once(Some("text/plain; charset=utf-8"), raw.as_bytes().to_vec()).await;
            assert_eq!(resp["media_kind"], "text", "raw={raw}: {resp}");
            assert_eq!(resp["content_type"], "text/plain; charset=utf-8");
            assert_eq!(resp["body"], Value::String(raw.to_owned()), "raw={raw}: {resp}");
            assert!(resp.get("body_base64").is_none(), "unexpected body_base64: {resp}");
        }

        let json_num = serve_once(Some("application/json"), b"123".to_vec()).await;
        assert_eq!(json_num["media_kind"], "json");
        assert_eq!(json_num["body"], json!(123));

        let no_ct_obj = serve_once(None, br#"{"ok":true}"#.to_vec()).await;
        assert_eq!(no_ct_obj["media_kind"], "json");
        assert_eq!(no_ct_obj["body"], json!({ "ok": true }));
    }

    #[tokio::test]
    async fn binary_responses_round_trip_losslessly_via_body_base64() {
        let png_bytes: Vec<u8> = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0xfe, 0x00];
        for ct in ["application/octet-stream", "image/png"] {
            let resp = serve_once(Some(ct), png_bytes.clone()).await;
            assert_eq!(resp["media_kind"], "binary", "ct={ct}: {resp}");
            assert_eq!(resp["content_type"], ct);
            assert!(resp["body"].is_null(), "ct={ct}: {resp}");
            let b64 = resp["body_base64"].as_str().expect("body_base64 present");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .expect("valid base64");
            assert_eq!(decoded, png_bytes);
        }

        let empty = serve_once(Some("application/octet-stream"), Vec::new()).await;
        assert_eq!(empty["media_kind"], "empty");
        assert!(empty["body"].is_null());
        assert!(empty.get("body_base64").is_none());

        // Binary PNG with missing Content-Type must be sniffed as binary, never corrupted as UTF-8.
        let no_ct_png = serve_once(None, png_bytes.clone()).await;
        assert_eq!(no_ct_png["media_kind"], "binary", "{no_ct_png}");
        assert!(no_ct_png["body"].is_null());
        let no_ct_decoded = base64::engine::general_purpose::STANDARD
            .decode(no_ct_png["body_base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(no_ct_decoded, png_bytes);

        // PDF bytes are valid UTF-8, so sniffing prevents corrupting them into MediaKind::Text.
        let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n".to_vec();
        let no_ct_pdf = serve_once(None, pdf_bytes.clone()).await;
        assert_eq!(no_ct_pdf["media_kind"], "binary", "{no_ct_pdf}");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(no_ct_pdf["body_base64"].as_str().unwrap())
                .unwrap(),
            pdf_bytes
        );

        // JSON with `+json` suffix and charset parameter parses as JSON.
        let problem_json = serve_once(
            Some("Application/Problem+JSON; charset=utf-8"),
            br#"{"title":"boom","status":502}"#.to_vec(),
        )
        .await;
        assert_eq!(problem_json["media_kind"], "json");
        assert_eq!(problem_json["body"], json!({ "title": "boom", "status": 502 }));

        // Malformed Content-Type falls back cleanly to sniffing.
        let malformed_text = serve_once(Some(";;;invalid"), b"42".to_vec()).await;
        assert_eq!(malformed_text["media_kind"], "text");
        assert_eq!(malformed_text["body"], json!("42"));

        let malformed_png = serve_once(Some("text/"), png_bytes.clone()).await;
        assert_eq!(malformed_png["media_kind"], "binary");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(malformed_png["body_base64"].as_str().unwrap())
                .unwrap(),
            png_bytes
        );

        // Missing Content-Type on UTF-8 scalar text stays text (not coerced to JSON number/bool).
        for raw in ["42", "true", "null"] {
            let resp = serve_once(None, raw.as_bytes().to_vec()).await;
            assert_eq!(resp["media_kind"], "text", "raw={raw}: {resp}");
            assert_eq!(resp["body"], Value::String(raw.to_owned()));
        }

        // WASM magic bytes disguised as text/plain must decode as binary.
        let wasm = b"\x00asm\x01\x00\x00\x00".to_vec();
        let wasm_resp = serve_once(Some("text/plain"), wasm.clone()).await;
        assert_eq!(wasm_resp["media_kind"], "binary");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(wasm_resp["body_base64"].as_str().unwrap())
                .unwrap(),
            wasm
        );
    }
}
