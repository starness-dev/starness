//! Built-in `@starness/http` async HTTP driver backed by `reqwest` + `rustls`.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, bail};
use reqwest::{Client, Method};
use secrecy::ExposeSecret;
use serde_json::{Map, Value, json};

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

    let bytes = response
        .bytes()
        .await
        .context("failed reading HTTP response body")?;

    exec.report_progress(
        ProgressKind::Http,
        format!("{method_str} {display_url} -> {status} ({} bytes)", bytes.len()),
    );

    let body_val = if bytes.is_empty() {
        Value::Null
    } else if let Ok(parsed_json) = serde_json::from_slice::<Value>(&bytes) {
        parsed_json
    } else {
        Value::String(String::from_utf8_lossy(&bytes).into_owned())
    };

    Ok(json!({
        "status": status,
        "ok": ok,
        "headers": resp_headers,
        "body": body_val,
    }))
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
}
