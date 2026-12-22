//! Built-in `@starness/exec` async subprocess command runner.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::builtins::child_isolation::{
    ChildPrivilegeConfig, apply_child_isolation, register_daemon_token_redactions,
};
use crate::builtins::secrets::{SecretScrubber, resolve_secret_string_map};
use crate::exec_ctx::ExecCtx;
use crate::trace::ProgressKind;

/// Executes an `ExecSpec` (or `list[str]`) command specification from `@starness/exec`.
/// Uses `kill_on_drop(true)` so exiting the owning state immediately terminates the child process.
pub async fn execute_command(
    exec: &ExecCtx,
    _ctx: Value,
    input: Value,
) -> anyhow::Result<Value> {
    let mut scrubber = SecretScrubber::with_exec(exec);
    let res = execute_command_inner(exec, &input, &mut scrubber).await;
    scrubber.scrub_outcome(res)
}

async fn execute_command_inner(
    exec: &ExecCtx,
    input: &Value,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<Value> {
    register_daemon_token_redactions(scrubber);
    let privileges = ChildPrivilegeConfig::from_process_env()?;

    let (cmd_vec, cwd, env_map, stdin_str, timeout_ms, check) = if let Some(arr) = input.as_array() {
        let args = parse_string_list(arr)?;
        (args, None, None, None, 60_000_u64, true)
    } else if let Some(obj) = input.as_object() {
        let arr = obj
            .get("cmd")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("ExecSpec missing `cmd` string list"))?;
        let args = parse_string_list(arr)?;
        let cwd = obj.get("cwd").and_then(Value::as_str).map(str::to_owned);
        let env_map = obj.get("env").and_then(Value::as_object).cloned();
        let stdin_str = obj.get("stdin").and_then(Value::as_str).map(str::to_owned);
        let timeout_ms = obj
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(60_000);
        let check = obj.get("check").and_then(Value::as_bool).unwrap_or(true);
        (args, cwd, env_map, stdin_str, timeout_ms, check)
    } else {
        bail!("`@starness/exec` input must be an ExecSpec object or string list");
    };

    let resolved_envs = resolve_secret_string_map(env_map.as_ref(), scrubber)?;

    let Some((program, args)) = cmd_vec.split_first() else {
        bail!("`@starness/exec` `cmd` must contain at least a program name");
    };

    let mut command = Command::new(program);
    apply_child_isolation(&mut command, privileges)?;
    command
        .args(args)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Place the child in its own process group so timeouts and state-exit cancellations
    // terminate grandchildren (for example `uv -> python -> DataLoader` workers), not just
    // the direct wrapper process.
    #[cfg(unix)]
    command.process_group(0);

    if stdin_str.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }

    if let Some(dir) = &cwd {
        command.current_dir(dir);
    }

    for (k, val_str) in &resolved_envs {
        command.env(k, val_str.expose_secret());
    }

    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn command `{program}`"))?;

    #[cfg(unix)]
    let mut pg_guard = ProcessGroupGuard::new(child.id());

    if let Some(stdin_payload) = stdin_str
        && let Some(mut child_stdin) = child.stdin.take()
    {
        child_stdin
            .write_all(stdin_payload.as_bytes())
            .await
            .context("failed writing stdin to child process")?;
        drop(child_stdin);
    }

    let stdout_pipe = child.stdout.take().context("child stdout not piped")?;
    let stderr_pipe = child.stderr.take().context("child stderr not piped")?;

    // Read both pipes line by line (forwarding each line as trace progress) while waiting
    // for exit. Everything runs in this future, so cancelling the invoke drops the child
    // (`kill_on_drop`), the process-group guard, and the readers together.
    let run = async {
        let (stdout_bytes, stderr_bytes, status) = tokio::try_join!(
            read_streamed(exec, stdout_pipe, ProgressKind::Stdout),
            read_streamed(exec, stderr_pipe, ProgressKind::Stderr),
            child.wait(),
        )?;
        Ok::<_, std::io::Error>((stdout_bytes, stderr_bytes, status))
    };

    let (stdout_bytes, stderr_bytes, status) =
        tokio::time::timeout(Duration::from_millis(timeout_ms), run)
            .await
            .map_err(|_| anyhow::anyhow!("command `{program}` timed out after {timeout_ms}ms"))?
            .with_context(|| format!("failed waiting on command `{program}`"))?;

    #[cfg(unix)]
    pg_guard.disarm();

    let code = status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    if check && !status.success() {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("command `{program}` exited with code {code}: {detail}");
    }

    Ok(json!({
        "code": code,
        "stdout": stdout,
        "stderr": stderr,
    }))
}

fn parse_string_list(arr: &[Value]) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("command element must be a string, got `{item}`"))?;
        out.push(s.to_owned());
    }
    Ok(out)
}

/// Reads `pipe` to EOF, returning all bytes and reporting each line as `stream` progress.
async fn read_streamed<R: AsyncRead + Unpin>(
    exec: &ExecCtx,
    pipe: R,
    stream: ProgressKind,
) -> std::io::Result<Vec<u8>> {
    let mut reader = BufReader::new(pipe);
    let mut all = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).await?;
        if n == 0 {
            break;
        }
        all.extend_from_slice(&line);
        if exec.progress_enabled() {
            let text = String::from_utf8_lossy(&line);
            exec.report_progress(stream, text.trim_end_matches(['\n', '\r']));
        }
    }
    Ok(all)
}

/// Ensures the child's dedicated process group (`process_group(0)`) is `SIGKILL`ed on timeout,
/// cancellation, or early drop so background grandchildren cannot outlive the owning state even
/// after env stripping and UID/GID privilege drops.
#[cfg(unix)]
struct ProcessGroupGuard {
    pgid: Option<i32>,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        let pgid = pid.and_then(|p| i32::try_from(p).ok()).filter(|&p| p > 0);
        Self { pgid }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            const SIGKILL: i32 = 9;
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // SAFETY: `kill(-pgid, SIGKILL)` signals the child's dedicated process group
            // created via `Command::process_group(0)` (`pgid > 0`).
            unsafe {
                let _ = kill(-pgid, SIGKILL);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_kills_grandchild_process_group() {
        let pid_file = std::env::temp_dir().join(format!(
            "starness_pg_test_{}_{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!("sleep 30 & echo $! > \"{}\"; wait", pid_file.display());
        let input = json!({
            "cmd": ["sh", "-c", script],
            "timeout_ms": 200,
            "check": false
        });

        let err = execute_command(&ExecCtx::empty(), Value::Null, input)
            .await
            .expect_err("command should time out");
        assert!(err.to_string().contains("timed out"), "unexpected error: {err}");

        // Give the kernel a brief moment to reap SIGKILLed grandchildren.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let pid_str = std::fs::read_to_string(&pid_file).expect("grandchild pid should be written");
        let _ = std::fs::remove_file(&pid_file);
        let grandchild_pid: i32 = pid_str.trim().parse().expect("valid pid");

        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: signal 0 checks whether `grandchild_pid` still exists.
        let alive = unsafe { kill(grandchild_pid, 0) } == 0;
        assert!(!alive, "grandchild pid {grandchild_pid} survived timeout");
    }

    #[tokio::test]
    async fn echoed_secret_on_zero_exit_is_scrubbed_from_output_and_trace() {
        let secret_val = "exec_ok_super_secret_987654";
        let secret_file = std::env::temp_dir().join(format!(
            "starness_exec_secret_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&secret_file, secret_val).unwrap();

        let hub = std::sync::Arc::new(crate::trace::TraceHub::new(
            "exec_scrub_test",
            std::collections::HashMap::new(),
        ));
        let exec = ExecCtx::new(
            Some(std::sync::Arc::clone(&hub)),
            Some(crate::exec_ctx::InvokeMeta {
                invoke_id: "inv_1".to_owned(),
                state: "run".to_owned(),
                src: "__starness_builtin_exec__".to_owned(),
                ordinal: 0,
                branch_name: None,
            }),
        );
        let input = json!({
            "cmd": ["sh", "-c", "printf 'out:%s\\n' \"$MY_TOK\"; printf 'err:%s\\n' \"$MY_TOK\" >&2"],
            "env": {
                "MY_TOK": {
                    "$starness_secret": {
                        "source": "file",
                        "name": secret_file.to_string_lossy(),
                        "prefix": "",
                        "optional": false
                    }
                }
            },
            "check": true
        });

        let out = execute_command(&exec, Value::Null, input)
            .await
            .expect("exit 0");
        let _ = std::fs::remove_file(&secret_file);

        let serialized_out = serde_json::to_string(&out).unwrap();
        assert!(!serialized_out.contains(secret_val), "leaked in Ok: {serialized_out}");
        assert!(serialized_out.contains("out:<secret:"), "{serialized_out}");
        assert!(serialized_out.contains("err:<secret:"), "{serialized_out}");

        let trace_json = serde_json::to_string(&hub.history()).unwrap();
        assert!(!trace_json.contains(secret_val), "leaked in trace: {trace_json}");
        assert!(trace_json.contains("<secret:"), "{trace_json}");
    }
}
