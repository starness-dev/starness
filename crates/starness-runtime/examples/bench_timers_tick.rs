//! Performance benchmark for `POST /internal/timers/tick` against a single SQLite snapshot read
//! baseline with `50` pending `instances` rows (`10` due, `40` future).
//!
//! Run with:
//! `cargo run --release -p starness-runtime --example bench_timers_tick`

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::{Value, json};
use starness_runtime::{
    HostCallbacks, InstanceStore, ServeDefinition, ServeOptions, SimulatedClock, SqliteStore,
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
            "starness-bench-timers-tick-{}-{ts}",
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

async fn post_json_keepalive(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    path: &str,
    body: Option<&Value>,
) -> anyhow::Result<(u16, Value)> {
    let payload = body
        .map(|v| serde_json::to_vec(v).unwrap())
        .unwrap_or_default();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        payload.len()
    );
    stream.write_all(req.as_bytes()).await?;
    if !payload.is_empty() {
        stream.write_all(&payload).await?;
    }
    read_one_http_response(stream, buf).await
}

fn percentile_ms(sorted_us: &[u128], pct: usize) -> f64 {
    assert!(!sorted_us.is_empty());
    let idx = ((sorted_us.len() - 1) * pct) / 100;
    sorted_us[idx] as f64 / 1_000.0
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let tmp = BenchTempDir::new()?;
    let db_path = tmp.path().join("timers_bench.db");
    let store = Arc::new(SqliteStore::open(
        db_path.to_str().context("non-UTF8 temp db path")?,
    )?);

    let star_src = r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "timer_bench",
    initial = S.waiting,
    context = {"delay_ms": 1000},
    states = {
        S.waiting: state(
            after = [after(delay = lambda ctx, _ev: ctx["delay_ms"], target = S.done)],
        ),
        S.done: final_state(),
    },
)
"#;
    let compiled =
        starness_starlark::compile_starlark_str("timer_bench.star", star_src, None)?;

    let sim_clock = Arc::new(SimulatedClock::with_wall_epoch_ms(10_000_000));
    let shutdown = Arc::new(Notify::new());
    let (listener, addr) = bind_serve_listener("127.0.0.1:0").await?;

    let serve_task = tokio::spawn(serve_charts_http(
        vec![ServeDefinition {
            chart: compiled,
            callbacks: HostCallbacks::with_builtins(),
            ui_sheet: None,
        }],
        listener,
        ServeOptions {
            bind_addr: addr.to_string(),
            instance_store: Some(Arc::clone(&store) as Arc<dyn InstanceStore>),
            clock: Some(Arc::clone(&sim_clock) as Arc<dyn starness_runtime::EngineClock>),
            shutdown: Some(Arc::clone(&shutdown)),
            ..ServeOptions::default()
        },
    ));

    let mut stream = TcpStream::connect(addr).await?;
    let _ = stream.set_nodelay(true);
    let mut read_buf = Vec::with_capacity(8192);

    // Seed 40 future instances (`delay_ms = 600_000`, far beyond all benchmark rounds).
    for i in 0..40 {
        let (st, _) = post_json_keepalive(
            &mut stream,
            &mut read_buf,
            "/machines/timer_bench/instances",
            Some(&json!({
                "id": format!("future-{i:02}"),
                "context": {"delay_ms": 600_000}
            })),
        )
        .await?;
        anyhow::ensure!(st == 201, "failed creating future-{i:02}: HTTP {st}");
    }

    // Baseline: single SQLite snapshot read latency across 100 reads.
    let mut baseline_us = Vec::with_capacity(100);
    for _ in 0..100 {
        let t0 = Instant::now();
        let snap = store.get_instance("timer_bench", "future-00")?;
        anyhow::ensure!(snap.is_some(), "missing baseline row");
        baseline_us.push(t0.elapsed().as_micros());
    }
    baseline_us.sort_unstable();
    let baseline_p50_ms = percentile_ms(&baseline_us, 50);
    let baseline_p99_ms = percentile_ms(&baseline_us, 99);

    // Treatment: 20 rounds of `POST /internal/timers/tick` with 50 pending rows (10 due + 40 future).
    const ROUNDS: usize = 20;
    let mut tick_us = Vec::with_capacity(ROUNDS);
    for round in 0..ROUNDS {
        for i in 0..10 {
            let (st, _) = post_json_keepalive(
                &mut stream,
                &mut read_buf,
                "/machines/timer_bench/instances",
                Some(&json!({
                    "id": format!("due-r{round:02}-{i:02}"),
                    "context": {"delay_ms": 1_000}
                })),
            )
            .await?;
            anyhow::ensure!(st == 201, "failed creating due instance: HTTP {st}");
        }

        // Advance clock by 2s so the 10 new instances are due while the 40 future rows stay pending.
        sim_clock.advance_ms(2_000.0);

        let t0 = Instant::now();
        let (st, body) =
            post_json_keepalive(&mut stream, &mut read_buf, "/internal/timers/tick", None).await?;
        let elapsed_us = t0.elapsed().as_micros();

        anyhow::ensure!(st == 200, "tick failed: HTTP {st} {body}");
        anyhow::ensure!(
            body["checked"] == 10 && body["woken"] == 10 && body["failed"] == 0,
            "unexpected tick counts on round {round}: {body}"
        );
        anyhow::ensure!(
            body["next_wake_at_epoch_ms"].is_i64(),
            "expected remaining future next_wake_at_epoch_ms: {body}"
        );
        tick_us.push(elapsed_us);
    }

    tick_us.sort_unstable();
    let tick_p50_ms = percentile_ms(&tick_us, 50);
    let tick_p99_ms = percentile_ms(&tick_us, 99);

    println!(
        "bench_timers_tick results (50 pending SQLite rows: 10 due, 40 future, {ROUNDS} rounds):"
    );
    println!("  baseline single SQLite snapshot read: p50={baseline_p50_ms:.3} ms  p99={baseline_p99_ms:.3} ms");
    println!("  POST /internal/timers/tick:           p50={tick_p50_ms:.3} ms  p99={tick_p99_ms:.3} ms");

    shutdown.notify_waiters();
    serve_task.await??;

    anyhow::ensure!(
        tick_p50_ms < 15.0,
        "FAIL: POST /internal/timers/tick median {tick_p50_ms:.3} ms exceeded 15.0 ms threshold"
    );
    Ok(())
}
