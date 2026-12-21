use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::{Value, json};
use starness_ir::UiViewSheet;
use starness_runtime::{
    BearerTokenAuthenticator, HostCallbacks, ServeDefinition, ServeOptions, SimulatedClock,
    bind_serve_listener, serve_charts_http,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;

struct BenchTempDir(PathBuf);

impl BenchTempDir {
    fn new() -> anyhow::Result<Self> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "starness-bench-serve-{}-{ts}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for BenchTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_workflow_bundle(workflows_dir: &Path, revision: usize) -> anyhow::Result<()> {
    std::fs::write(
        workflows_dir.join("shared.star"),
        format!("BUNDLE_REV = {revision}\n"),
    )?;
    for idx in 1..=3 {
        let machine_id = format!("bench_flow_{idx}");
        let star_src = format!(
            r#"
load("shared.star", "BUNDLE_REV")
S = state_space("waiting", "done")
chart = statechart(
    id = "{machine_id}",
    initial = S.waiting,
    context = {{"rev": BUNDLE_REV, "slot": {idx}}},
    states = {{
        S.waiting: state(
            after = [after(delay = 300000, target = S.done)],
            on = [transition(event = "COMPLETE", target = S.done)],
        ),
        S.done: final_state(),
    }},
)
"#
        );
        std::fs::write(workflows_dir.join(format!("flow_{idx}.star")), star_src)?;
    }
    let ui_src = format!(
        r#"{{
  "machine": "bench_flow_1",
  "views": {{
    "waiting": {{
      "root": "card",
      "elements": {{
        "card": {{ "type": "Card", "props": {{ "title": "Bench Flow rev {revision}" }} }}
      }}
    }}
  }}
}}"#
    );
    std::fs::write(workflows_dir.join("flow_1.ui.json"), ui_src)?;
    Ok(())
}

fn load_initial_definitions(workflows_dir: &Path) -> anyhow::Result<Vec<ServeDefinition>> {
    let ui_raw = std::fs::read_to_string(workflows_dir.join("flow_1.ui.json"))?;
    let sheet = UiViewSheet::from_json_str(&ui_raw)?;
    let mut defs = Vec::with_capacity(3);
    for idx in 1..=3 {
        let chart = starness_starlark::compile_starlark_file(
            workflows_dir.join(format!("flow_{idx}.star")),
            None,
        )?;
        defs.push(ServeDefinition {
            chart,
            callbacks: HostCallbacks::with_builtins(),
            ui_sheet: if idx == 1 { Some(sheet.clone()) } else { None },
        });
    }
    Ok(defs)
}

async fn read_one_http_response(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> anyhow::Result<(u16, Value)> {
    let mut scratch = [0_u8; 4096];
    loop {
        if let Some(sep) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(&buf[..sep])?;
            let status: u16 = head
                .lines()
                .next()
                .context("missing HTTP status line")?
                .split_whitespace()
                .nth(1)
                .context("missing HTTP status token")?
                .parse()?;
            let content_len: usize = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse().ok()
                    } else {
                        None
                    }
                })
                .context("missing Content-Length on keep-alive response")?;
            let total_needed = sep + 4 + content_len;
            if buf.len() >= total_needed {
                let body_val: Value = serde_json::from_slice(&buf[sep + 4..total_needed])?;
                buf.drain(..total_needed);
                return Ok((status, body_val));
            }
        }
        let n = stream.read(&mut scratch).await?;
        if n == 0 {
            anyhow::bail!("unexpected EOF on keep-alive benchmark connection");
        }
        buf.extend_from_slice(&scratch[..n]);
    }
}

fn percentile_ms(sorted_us: &[u128], pct: usize) -> f64 {
    assert!(!sorted_us.is_empty());
    let idx = ((sorted_us.len() - 1) * pct) / 100;
    sorted_us[idx] as f64 / 1_000.0
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let bench_dir = BenchTempDir::new()?;
    let db_path = bench_dir.path().join("bench.db");
    let workflows_dir = bench_dir.path().join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    write_workflow_bundle(&workflows_dir, 1)?;
    let defs = load_initial_definitions(&workflows_dir)?;

    let token = "bench_serve_secret_token";
    let clock = Arc::new(SimulatedClock::with_wall_epoch_ms(1_700_000_000_000));
    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await?;
    let shutdown = Arc::new(Notify::new());
    let server_task = tokio::spawn(serve_charts_http(
        defs,
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            db: db_path.to_string_lossy().into_owned(),
            shutdown: Some(Arc::clone(&shutdown)),
            clock: Some(clock),
            reload_paths: vec![workflows_dir.clone()],
            authenticator: Some(Arc::new(BearerTokenAuthenticator::from_str_secret(token))),
            ..ServeOptions::default()
        },
    ));

    let mut conn = TcpStream::connect(addr).await?;
    conn.set_nodelay(true)?;
    let mut read_buf = Vec::with_capacity(8192);

    for i in 0..50 {
        let body = format!(r#"{{"id":"seeded-{i}"}}"#);
        let req = format!(
            "POST /machines/bench_flow_1/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        conn.write_all(req.as_bytes()).await?;
        let (status, _) = read_one_http_response(&mut conn, &mut read_buf).await?;
        anyhow::ensure!(status == 201, "seed instance {i} returned {status}");
    }

    let blob_req = format!(
        "POST /machines/bench_flow_1/instances/seeded-0/files HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nX-Filename: seed.bin\r\nContent-Length: 4096\r\n\r\n"
    );
    conn.write_all(blob_req.as_bytes()).await?;
    conn.write_all(&vec![b'Z'; 4096]).await?;
    let (blob_status, _) = read_one_http_response(&mut conn, &mut read_buf).await?;
    anyhow::ensure!(blob_status == 201, "seed blob upload returned {blob_status}");

    let health_req = format!(
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
    );

    for _ in 0..100 {
        conn.write_all(health_req.as_bytes()).await?;
        let (st, val) = read_one_http_response(&mut conn, &mut read_buf).await?;
        anyhow::ensure!(st == 200 && val["ok"] == true, "warmup /health failed");
    }

    const ROUNDS: usize = 5;
    const REQS_PER_ROUND: usize = 1_000;
    let mut round_p50_ms = Vec::with_capacity(ROUNDS);
    let mut round_p99_ms = Vec::with_capacity(ROUNDS);
    let mut all_health_us = Vec::with_capacity(ROUNDS * REQS_PER_ROUND);
    let mut health_errors = 0_usize;
    let mut health_verified = 0_usize;

    for _ in 0..ROUNDS {
        let mut samples_us = Vec::with_capacity(REQS_PER_ROUND);
        for _ in 0..REQS_PER_ROUND {
            let t0 = Instant::now();
            conn.write_all(health_req.as_bytes()).await?;
            let (st, body) = read_one_http_response(&mut conn, &mut read_buf).await?;
            let elapsed_us = t0.elapsed().as_micros();
            if st == 200
                && body["ok"] == true
                && body["live_instances"] == 50
                && body["disk_used_bytes"].as_u64().unwrap_or(0) >= 4096
                && body["next_wake_at_epoch_ms"].is_i64()
            {
                health_verified += 1;
            } else {
                health_errors += 1;
            }
            samples_us.push(elapsed_us);
            all_health_us.push(elapsed_us);
        }
        samples_us.sort_unstable();
        round_p50_ms.push(percentile_ms(&samples_us, 50));
        round_p99_ms.push(percentile_ms(&samples_us, 99));
    }

    all_health_us.sort_unstable();
    round_p50_ms.sort_by(f64::total_cmp);
    round_p99_ms.sort_by(f64::total_cmp);
    let health_p50 = round_p50_ms[ROUNDS / 2];
    let health_p99 = round_p99_ms[ROUNDS / 2];

    let reload_req = format!(
        "POST /reload HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
    );
    for warm in 0..2 {
        write_workflow_bundle(&workflows_dir, warm + 2)?;
        conn.write_all(reload_req.as_bytes()).await?;
        let (st, body) = read_one_http_response(&mut conn, &mut read_buf).await?;
        anyhow::ensure!(st == 200 && body["ok"] == true, "warmup /reload failed");
    }

    const RELOAD_COUNT: usize = 20;
    let mut reload_us = Vec::with_capacity(RELOAD_COUNT);
    let mut reload_errors = 0_usize;
    let mut reload_verified = 0_usize;
    for i in 0..RELOAD_COUNT {
        write_workflow_bundle(&workflows_dir, 10 + i)?;
        let t0 = Instant::now();
        conn.write_all(reload_req.as_bytes()).await?;
        let (st, body) = read_one_http_response(&mut conn, &mut read_buf).await?;
        let elapsed_us = t0.elapsed().as_micros();
        if st == 200
            && body["ok"] == true
            && body["machines"].as_array().map_or(0, Vec::len) == 3
        {
            reload_verified += 1;
        } else {
            reload_errors += 1;
        }
        reload_us.push(elapsed_us);
    }
    reload_us.sort_unstable();
    let reload_p50 = percentile_ms(&reload_us, 50);
    let reload_p99 = percentile_ms(&reload_us, 99);

    drop(conn);
    shutdown.notify_waiters();
    server_task.await??;

    let report = json!({
        "health_keep_alive": {
            "rounds": ROUNDS,
            "requests_per_round": REQS_PER_ROUND,
            "verified_responses": health_verified,
            "errors": health_errors,
            "median_p50_ms": health_p50,
            "p50_range_ms": [round_p50_ms[0], round_p50_ms[ROUNDS - 1]],
            "median_p99_ms": health_p99,
            "p99_range_ms": [round_p99_ms[0], round_p99_ms[ROUNDS - 1]],
            "overall_p99_ms": percentile_ms(&all_health_us, 99),
            "p99_gate_ms": 5.0,
        },
        "hot_reload": {
            "reloads": RELOAD_COUNT,
            "bundle_files": 5,
            "verified_reloads": reload_verified,
            "errors": reload_errors,
            "median_p50_ms": reload_p50,
            "p99_ms": reload_p99,
            "range_ms": [
                reload_us[0] as f64 / 1_000.0,
                reload_us[RELOAD_COUNT - 1] as f64 / 1_000.0
            ],
            "p50_gate_ms": 50.0,
        }
    });
    println!("{}", serde_json::to_string_pretty(&report)?);

    anyhow::ensure!(health_errors == 0, "observed {health_errors} /health errors");
    anyhow::ensure!(
        health_verified == ROUNDS * REQS_PER_ROUND,
        "incomplete /health work count: {health_verified}"
    );
    anyhow::ensure!(
        health_p99 <= 5.0,
        "GET /health keep-alive p99 {health_p99:.3} ms exceeded 5.0 ms gate"
    );
    anyhow::ensure!(reload_errors == 0, "observed {reload_errors} /reload errors");
    anyhow::ensure!(
        reload_verified == RELOAD_COUNT,
        "incomplete /reload work count: {reload_verified}"
    );
    anyhow::ensure!(
        reload_p50 <= 50.0,
        "POST /reload median {reload_p50:.3} ms exceeded 50.0 ms gate"
    );

    Ok(())
}
