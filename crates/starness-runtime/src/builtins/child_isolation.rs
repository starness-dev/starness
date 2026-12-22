//! Shared child-process isolation helpers for `@starness/exec`, `@starness/acp`, and stdio `@starness/mcp`.
//!
//! Strips daemon-scoped environment variables, optionally drops Unix UID/GID privileges, and
//! registers daemon tokens for redaction across child output and trace streams.

use secrecy::SecretString;
use tokio::process::Command;

use crate::builtins::secrets::SecretScrubber;

/// Environment variable holding the HTTP server bearer token (`starness serve`).
pub const SERVE_TOKEN_ENV: &str = "STARNESS_SERVE_TOKEN";

/// Optional Unix UID applied to workflow-spawned child processes (`@starness/exec`,
/// `@starness/acp`, and stdio `@starness/mcp`) so untrusted tool/agent code runs unprivileged.
pub const CHILD_UID_ENV: &str = "STARNESS_CHILD_UID";

/// Optional Unix GID applied to workflow-spawned child processes alongside [`CHILD_UID_ENV`].
pub const CHILD_GID_ENV: &str = "STARNESS_CHILD_GID";

/// Daemon-only environment variables stripped from every workflow-spawned child process
/// (`@starness/exec`, `@starness/acp`, and stdio `@starness/mcp`).
///
/// Security boundary: the host daemon holds server auth tokens, AI gateway credentials, and
/// lifecycle hook commands that untrusted workflow subprocesses must never inherit.
/// `STARNESS_MCP_BRIDGE_TOKEN` is intentionally excluded because it is a per-turn ephemeral
/// loopback token injected explicitly for turn-scoped MCP bridge children.
pub const DAEMON_ONLY_ENV_VARS: &[&str] = &[
    SERVE_TOKEN_ENV,
    crate::builtins::llm::AI_GATEWAY_TOKEN_ENV,
    "STARNESS_TIMER_CALLBACK_URL",
    "STARNESS_SERVE_AUTH_HEADER",
    "STARNESS_KEEP_AWAKE_CMD",
    "STARNESS_KEEP_AWAKE_ACQUIRE_ARGS",
    "STARNESS_KEEP_AWAKE_RELEASE_ARGS",
];

/// Optional Unix UID/GID privilege-drop configuration parsed from [`CHILD_UID_ENV`] and
/// [`CHILD_GID_ENV`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChildPrivilegeConfig {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

impl ChildPrivilegeConfig {
    /// Reads and validates [`CHILD_UID_ENV`] and [`CHILD_GID_ENV`] from the current process env.
    pub fn from_process_env() -> anyhow::Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Reads and validates [`CHILD_UID_ENV`] and [`CHILD_GID_ENV`] from a caller-provided lookup.
    pub fn from_lookup<F>(mut lookup: F) -> anyhow::Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let uid = parse_optional_id_env(CHILD_UID_ENV, lookup(CHILD_UID_ENV))?;
        let gid = parse_optional_id_env(CHILD_GID_ENV, lookup(CHILD_GID_ENV))?;
        Ok(Self { uid, gid })
    }
}

fn parse_optional_id_env(var_name: &str, raw: Option<String>) -> anyhow::Result<Option<u32>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed.parse::<u32>().map_err(|err| {
        anyhow::anyhow!(
            "invalid `{var_name}` value `{trimmed}`: expected an unsigned 32-bit integer ({err})"
        )
    })?;
    Ok(Some(parsed))
}

/// Registers daemon-scoped tokens (`STARNESS_AI_GATEWAY_TOKEN` and `STARNESS_SERVE_TOKEN`)
/// from the host process environment on `scrubber` (and its attached [`crate::exec_ctx::ExecCtx`])
/// so any leaked token material is redacted from child stdout, stderr, trace progress events, and
/// returned JSON/error outcomes.
pub fn register_daemon_token_redactions(scrubber: &mut SecretScrubber) {
    register_daemon_token_redactions_from(scrubber, |k| std::env::var(k).ok());
}

/// Registers daemon-scoped tokens from a caller-provided env lookup onto `scrubber` and its
/// attached [`crate::exec_ctx::ExecCtx`].
pub fn register_daemon_token_redactions_from<F>(scrubber: &mut SecretScrubber, mut lookup: F)
where
    F: FnMut(&str) -> Option<String>,
{
    for var in [crate::builtins::llm::AI_GATEWAY_TOKEN_ENV, SERVE_TOKEN_ENV] {
        if let Some(val) = lookup(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                scrubber.register(var, &SecretString::from(trimmed.to_owned()));
            }
        }
    }
}

/// Removes all [`DAEMON_ONLY_ENV_VARS`] from `cmd`'s inherited environment.
pub fn strip_daemon_env(cmd: &mut Command) {
    for var in DAEMON_ONLY_ENV_VARS {
        cmd.env_remove(var);
    }
}

/// Applies daemon-environment stripping and optional Unix UID/GID privilege drop to a child
/// [`Command`]. Call this before applying explicit per-step `env` or turn MCP bridge vars so
/// daemon credentials are shed while `STARNESS_MCP_BRIDGE_TOKEN` and explicit step env stay intact.
pub fn apply_child_isolation(
    cmd: &mut Command,
    privileges: ChildPrivilegeConfig,
) -> anyhow::Result<()> {
    strip_daemon_env(cmd);
    apply_child_privileges(cmd, privileges)
}

#[cfg(unix)]
fn apply_child_privileges(
    cmd: &mut Command,
    privileges: ChildPrivilegeConfig,
) -> anyhow::Result<()> {
    // Drop GID before UID (matching POSIX privilege-drop ordering; stdlib executes `setgid`
    // before `setuid` in the pre-exec hook so unprivileged children cannot retain daemon groups).
    if let Some(gid) = privileges.gid {
        cmd.gid(gid);
    }
    if let Some(uid) = privileges.uid {
        cmd.uid(uid);
    }
    Ok(())
}

#[cfg(not(unix))]
fn apply_child_privileges(
    _cmd: &mut Command,
    privileges: ChildPrivilegeConfig,
) -> anyhow::Result<()> {
    if privileges.uid.is_some() || privileges.gid.is_some() {
        anyhow::bail!(
            "`{CHILD_UID_ENV}` / `{CHILD_GID_ENV}` child privilege drop is only supported on Unix platforms"
        );
    }
    Ok(())
}
