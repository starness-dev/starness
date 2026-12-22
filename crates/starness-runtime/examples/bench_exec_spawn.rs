use std::time::Instant;

use serde_json::{Value, json};
use starness_runtime::ExecCtx;
use starness_runtime::builtins::exec::execute_command;

const WARMUP_RUNS: usize = 10;
const MEASURED_RUNS: usize = 100;

fn percentile_ms(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let exec = ExecCtx::empty();
    let input = json!({
        "cmd": ["/usr/bin/true"],
        "check": true,
    });

    for _ in 0..WARMUP_RUNS {
        let out = execute_command(&exec, Value::Null, input.clone()).await?;
        anyhow::ensure!(out["code"] == 0, "warmup /usr/bin/true failed: {out}");
    }

    let mut samples_ms = Vec::with_capacity(MEASURED_RUNS);
    for _ in 0..MEASURED_RUNS {
        let started = Instant::now();
        let out = execute_command(&exec, Value::Null, input.clone()).await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        anyhow::ensure!(out["code"] == 0, "/usr/bin/true failed: {out}");
        samples_ms.push(elapsed_ms);
    }

    samples_ms.sort_by(f64::total_cmp);
    let median = percentile_ms(&samples_ms, 0.50);
    let p95 = percentile_ms(&samples_ms, 0.95);
    let p99 = percentile_ms(&samples_ms, 0.99);
    let min = samples_ms.first().copied().unwrap_or(0.0);
    let max = samples_ms.last().copied().unwrap_or(0.0);

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "benchmark": "exec_spawn_true",
            "runs": MEASURED_RUNS,
            "warmup_runs": WARMUP_RUNS,
            "min_ms": (min * 1000.0).round() / 1000.0,
            "median_ms": (median * 1000.0).round() / 1000.0,
            "p95_ms": (p95 * 1000.0).round() / 1000.0,
            "p99_ms": (p99 * 1000.0).round() / 1000.0,
            "max_ms": (max * 1000.0).round() / 1000.0,
        }))?
    );
    Ok(())
}
