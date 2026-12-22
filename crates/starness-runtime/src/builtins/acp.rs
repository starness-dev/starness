//! Built-in `@starness/acp` Agent Client Protocol (ACP v1) client driver and agent server.
//!
//! Supports both:
//! - **ACP Client (`execute_acp_turn`)**: Spawns and drives external ACP agents (`agy acp`,
//!   `opencode acp`, `claude-agent-acp`, `codex-acp`, or `starness acp <subchart.star>`) over
//!   newline-delimited JSON-RPC 2.0 `stdio`.
//! - **ACP Agent Server (`serve_chart_as_acp_agent`)**: Exposes a `CompiledChart` / `StarnessActor`
//!   over `stdio` as a compliant ACP v1 Agent for IDEs (Zed, JetBrains, Neovim) or parent workflows.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use starness_starlark::CompiledChart;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use crate::engine::MachineStatus as Status;

use crate::builtins::child_isolation::{
    ChildPrivilegeConfig, apply_child_isolation, register_daemon_token_redactions,
};
use crate::builtins::llm::{AI_GATEWAY_TOKEN_ENV, AI_GATEWAY_URL_ENV};
use crate::builtins::mcp::{BridgeLaunchSpec, TurnMcpServer};
use crate::builtins::render_state_context_block;
use crate::pricing::{
    DriverFamily, PricingService, parse_billing_mode_value, parse_model_pricing_value,
};
use crate::exec_ctx::ExecCtx;
use crate::trace::ProgressKind;
use crate::usage::UsageSample;
use crate::{HostCallbacks, StarnessActor};
use starness_ir::{BillingMode, ModelPricing, TokenUsage};

/// Permission enforcement policy for ACP agent-to-client RPCs (`fs/read_text_file`,
/// `fs/write_text_file`, `terminal/create`, and `session/request_permission`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AcpPermissionPolicy {
    /// Allows `cwd`-scoped file reads/writes and auto-approves permission requests.
    #[default]
    AutoApprove,
    /// Allows `cwd`-scoped reads and read-only permission requests; denies writes, terminal creation, and mutating permissions.
    ReadOnly,
    /// Denies all host file reads, file writes, terminal creation, and permission requests (tools-only sandbox).
    DenyAll,
}

impl AcpPermissionPolicy {
    pub fn from_agent_spec(agent: &serde_json::Map<String, Value>) -> anyhow::Result<Self> {
        let raw = agent
            .get("permission_mode")
            .or_else(|| agent.get("config").and_then(|c| c.get("permission_mode")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match raw {
            Some(mode) => Self::parse(mode),
            None => {
                let sandbox = agent
                    .get("config")
                    .and_then(|c| c.get("sandbox"))
                    .and_then(Value::as_str)
                    .map(str::trim);
                if matches!(sandbox, Some("read-only" | "read_only" | "readonly")) {
                    Ok(Self::ReadOnly)
                } else {
                    Ok(Self::AutoApprove)
                }
            }
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto_approve" | "auto-approve" | "auto" | "acceptedits" | "accept_edits"
            | "bypasspermissions" => Ok(Self::AutoApprove),
            "read_only" | "read-only" | "readonly" | "plan" => Ok(Self::ReadOnly),
            "deny_all" | "deny-all" | "deny" | "none" => Ok(Self::DenyAll),
            other => bail!(
                "unsupported ACP `permission_mode` `{other}` (expected `auto_approve`, `read_only`, or `deny_all`)"
            ),
        }
    }
}

/// Recognized coding-agent CLI families whose provider base URLs and gateway auth flags can be
/// injected automatically when `STARNESS_AI_GATEWAY_URL` is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpAgentKind {
    Claude,
    Codex,
    Gemini,
    OpenCode,
}

/// Host AI gateway settings read from `STARNESS_AI_GATEWAY_URL` and `STARNESS_AI_GATEWAY_TOKEN`.
#[derive(Debug, Clone, Default)]
pub struct AcpGatewayEnvConfig {
    pub base_url: Option<String>,
    pub token: Option<SecretString>,
}

impl AcpGatewayEnvConfig {
    /// Reads AI gateway settings from the current process environment.
    pub fn from_process_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Reads AI gateway settings from a caller-provided env lookup.
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let base_url = lookup(AI_GATEWAY_URL_ENV)
            .map(|v| v.trim().trim_end_matches('/').to_owned())
            .filter(|v| !v.is_empty());
        let token = lookup(AI_GATEWAY_TOKEN_ENV)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(SecretString::from);
        Self { base_url, token }
    }
}

/// Provider-specific env vars and CLI config flags injected into a coding-agent child process
/// when routing through `STARNESS_AI_GATEWAY_URL`.
#[derive(Debug, Default)]
pub struct AcpGatewayInjection {
    pub env: Vec<(String, SecretString)>,
    pub extra_args: Vec<String>,
}

/// Identifies the coding-agent family from its Starness `protocol`, executable path, and args.
pub fn detect_acp_agent_kind(
    protocol: &str,
    command_prog: &str,
    args: &[String],
) -> Option<AcpAgentKind> {
    match protocol {
        "CLAUDE_CLI" => return Some(AcpAgentKind::Claude),
        "CODEX_CLI" => return Some(AcpAgentKind::Codex),
        "AGY_CLI" => return None,
        _ => {}
    }

    let basename = Path::new(command_prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(command_prog)
        .to_ascii_lowercase();

    if let Some(kind) = classify_agent_token(&basename) {
        return Some(kind);
    }

    // Handle wrapper launchers such as `npx @google/gemini-cli --acp` or `env claude-agent-acp`.
    if matches!(
        basename.as_str(),
        "env" | "npx" | "bunx" | "node" | "pnpx" | "pnpm"
    ) {
        for arg in args {
            if arg.starts_with('-') {
                continue;
            }
            if let Some(kind) = classify_agent_token(&arg.to_ascii_lowercase()) {
                return Some(kind);
            }
            break;
        }
    }

    None
}

fn classify_agent_token(token: &str) -> Option<AcpAgentKind> {
    if token.contains("claude") {
        Some(AcpAgentKind::Claude)
    } else if token.contains("codex") {
        Some(AcpAgentKind::Codex)
    } else if token.contains("gemini") {
        Some(AcpAgentKind::Gemini)
    } else if token.contains("opencode") {
        Some(AcpAgentKind::OpenCode)
    } else {
        None
    }
}

struct AcpGatewayProfile {
    route_segment: &'static str,
    base_url_env: Option<&'static str>,
    api_key_env: Option<&'static str>,
    byok_env_keys: &'static [&'static str],
    extra_env: &'static [(&'static str, &'static str)],
}

impl AcpAgentKind {
    const fn gateway_profile(self) -> AcpGatewayProfile {
        match self {
            Self::Claude => AcpGatewayProfile {
                route_segment: "anthropic",
                base_url_env: Some("ANTHROPIC_BASE_URL"),
                api_key_env: Some("ANTHROPIC_API_KEY"),
                byok_env_keys: &["ANTHROPIC_API_KEY"],
                extra_env: &[],
            },
            Self::Codex => AcpGatewayProfile {
                route_segment: "openai",
                base_url_env: None,
                api_key_env: Some("OPENAI_API_KEY"),
                byok_env_keys: &["OPENAI_API_KEY"],
                extra_env: &[],
            },
            Self::Gemini => AcpGatewayProfile {
                route_segment: "gemini",
                base_url_env: Some("GOOGLE_GEMINI_BASE_URL"),
                api_key_env: Some("GEMINI_API_KEY"),
                byok_env_keys: &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
                // Gemini CLI exits with code 55 in untrusted headless directories unless workspace
                // trust is explicitly enabled.
                extra_env: &[("GEMINI_CLI_TRUST_WORKSPACE", "true")],
            },
            Self::OpenCode => AcpGatewayProfile {
                route_segment: "",
                base_url_env: None,
                api_key_env: None,
                byok_env_keys: &[
                    "OPENCODE_CONFIG_CONTENT",
                    "ANTHROPIC_API_KEY",
                    "OPENAI_API_KEY",
                    "GEMINI_API_KEY",
                    "GOOGLE_GENERATIVE_AI_API_KEY",
                    "OPENROUTER_API_KEY",
                    "MISTRAL_API_KEY",
                    "FIREWORKS_API_KEY",
                ],
                extra_env: &[],
            },
        }
    }
}

fn non_empty_json_str(val: Option<&Value>) -> bool {
    val.and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

fn read_json_file(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Resolves the home directory of the target child user (looking up `STARNESS_CHILD_UID` in
/// `/etc/passwd` on Unix when set, otherwise falling back to `HOME` / `USERPROFILE`).
pub fn resolve_child_home_dir(privileges: &ChildPrivilegeConfig) -> Option<PathBuf> {
    #[cfg(unix)]
    if let Some(uid) = privileges.uid
        && let Ok(passwd) = std::fs::read_to_string("/etc/passwd")
    {
        let uid_str = uid.to_string();
        for line in passwd.lines() {
            let mut fields = line.split(':');
            let _user = fields.next();
            let _pw = fields.next();
            let line_uid = fields.next();
            let _gid = fields.next();
            let _gecos = fields.next();
            let home = fields.next();
            if line_uid == Some(uid_str.as_str())
                && let Some(home_dir) = home
                && !home_dir.trim().is_empty()
            {
                return Some(PathBuf::from(home_dir.trim()));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = privileges;

    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Detects whether canonical subscription/interactive OAuth credentials already exist for `kind`
/// under `home_dir` (or `explicit_env` / process env for `CLAUDE_CODE_OAUTH_TOKEN`).
///
/// Used only when `billing == BillingMode::Auto` so a user who authenticated their coding agent
/// via subscription login is not silently overridden with API gateway billing. Workflows that
/// require a hard guarantee against API spend should set `billing = "subscription"`.
pub fn has_subscription_credentials(
    kind: AcpAgentKind,
    home_dir: Option<&Path>,
    explicit_env: &indexmap::IndexMap<String, SecretString>,
) -> bool {
    match kind {
        AcpAgentKind::Claude => {
            if explicit_env
                .get("CLAUDE_CODE_OAUTH_TOKEN")
                .is_some_and(|v| !v.expose_secret().trim().is_empty())
                || std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
            {
                return true;
            }
            let Some(home) = home_dir else {
                return false;
            };
            let Some(json) = read_json_file(&home.join(".claude").join(".credentials.json")) else {
                return false;
            };
            json.get("claudeAiOauth").is_some_and(|oauth| {
                non_empty_json_str(oauth.get("accessToken"))
                    || non_empty_json_str(oauth.get("refreshToken"))
            })
        }
        AcpAgentKind::Codex => {
            let Some(home) = home_dir else {
                return false;
            };
            let Some(json) = read_json_file(&home.join(".codex").join("auth.json")) else {
                return false;
            };
            // Ignore API-key-only `auth.json` files so only ChatGPT/OAuth subscription logins
            // suppress gateway routing.
            json.get("tokens").is_some_and(|tokens| {
                non_empty_json_str(tokens.get("access_token"))
                    || non_empty_json_str(tokens.get("refresh_token"))
                    || non_empty_json_str(tokens.get("id_token"))
            })
        }
        AcpAgentKind::Gemini => {
            let Some(home) = home_dir else {
                return false;
            };
            let Some(json) = read_json_file(&home.join(".gemini").join("oauth_creds.json")) else {
                return false;
            };
            non_empty_json_str(json.get("access_token"))
                || non_empty_json_str(json.get("refresh_token"))
        }
        AcpAgentKind::OpenCode => {
            let auth_path = home_dir
                .map(|h| h.join(".local").join("share").join("opencode").join("auth.json"))
                .or_else(|| {
                    std::env::var_os("XDG_DATA_HOME")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                        .map(|d| d.join("opencode").join("auth.json"))
                });
            let Some(path) = auth_path else {
                return false;
            };
            let Some(Value::Object(providers)) = read_json_file(&path) else {
                return false;
            };
            providers.values().any(|entry| {
                non_empty_json_str(entry.get("access"))
                    || non_empty_json_str(entry.get("refresh"))
                    || non_empty_json_str(entry.get("key"))
                    || non_empty_json_str(entry.get("token"))
            })
        }
    }
}

/// Pure policy decision for whether an ACP turn should route through `STARNESS_AI_GATEWAY_URL`.
pub fn should_use_acp_gateway(
    billing: BillingMode,
    has_byok: bool,
    has_subscription: bool,
    gateway_configured: bool,
) -> bool {
    if !gateway_configured || has_byok {
        return false;
    }
    match billing {
        BillingMode::Subscription | BillingMode::Local => false,
        BillingMode::Api => true,
        BillingMode::Auto => !has_subscription,
    }
}

fn opencode_gateway_config_json(trimmed_base: &str, token: Option<&SecretString>) -> String {
    let api_key = token.map(|t| t.expose_secret().to_owned());
    let make_provider = |path: &str| {
        let mut opts = serde_json::Map::new();
        opts.insert("baseURL".to_owned(), json!(format!("{trimmed_base}{path}")));
        if let Some(ref k) = api_key {
            opts.insert("apiKey".to_owned(), json!(k));
        }
        json!({ "options": Value::Object(opts) })
    };
    json!({
        "provider": {
            "anthropic": make_provider("/acp/anthropic/v1"),
            "openai": make_provider("/acp/openai/v1"),
            "google": make_provider("/acp/gemini/v1beta"),
            "mistral": make_provider("/llm/mistral/v1"),
            "fireworks-ai": make_provider("/llm/fireworks-ai/v1"),
        }
    })
    .to_string()
}

fn has_codex_model_provider_override(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let trimmed = arg.trim();
        let entry = if let Some(rest) = trimmed.strip_prefix("--config=") {
            rest
        } else if let Some(rest) = trimmed.strip_prefix("-c") {
            rest.strip_prefix('=').unwrap_or(rest)
        } else {
            trimmed
        };
        entry
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == "model_provider")
    })
}

fn codex_gateway_config_args(openai_base: &str) -> Vec<String> {
    let base_url_lit = serde_json::to_string(openai_base).unwrap_or_default();
    // Route Codex over HTTP Responses API via a custom `starness` provider profile
    // so it does not attempt an unsupported WebSocket connection on the built-in
    // `openai` provider.
    vec![
        "-c".to_owned(),
        r#"model_provider="starness""#.to_owned(),
        "-c".to_owned(),
        r#"model_providers.starness.name="starness""#.to_owned(),
        "-c".to_owned(),
        format!("model_providers.starness.base_url={base_url_lit}"),
        "-c".to_owned(),
        r#"model_providers.starness.env_key="OPENAI_API_KEY""#.to_owned(),
        "-c".to_owned(),
        r#"model_providers.starness.wire_api="responses""#.to_owned(),
    ]
}

/// Builds provider-specific gateway env vars and CLI flags for `kind` when
/// `STARNESS_AI_GATEWAY_URL` is configured and `explicit_env` supplies no BYOK provider key.
///
/// Explicit keys in `explicit_env` always take precedence and are never overwritten.
pub fn build_acp_gateway_injection(
    kind: AcpAgentKind,
    gateway: &AcpGatewayEnvConfig,
    explicit_env: &indexmap::IndexMap<String, SecretString>,
    existing_args: &[String],
) -> AcpGatewayInjection {
    let Some(base_url) = gateway.base_url.as_deref() else {
        return AcpGatewayInjection::default();
    };
    let trimmed_base = base_url.trim().trim_end_matches('/');
    if trimmed_base.is_empty() {
        return AcpGatewayInjection::default();
    }

    let profile = kind.gateway_profile();
    if profile
        .byok_env_keys
        .iter()
        .any(|key| explicit_env.contains_key(*key))
    {
        return AcpGatewayInjection::default();
    }

    let mut out = AcpGatewayInjection::default();

    if kind == AcpAgentKind::OpenCode {
        let cfg_json = opencode_gateway_config_json(trimmed_base, gateway.token.as_ref());
        out.env
            .push(("OPENCODE_CONFIG_CONTENT".to_owned(), SecretString::from(cfg_json)));
        return out;
    }

    let route_url = format!("{trimmed_base}/acp/{}", profile.route_segment);
    if let Some(base_url_env) = profile.base_url_env
        && !explicit_env.contains_key(base_url_env)
    {
        out.env
            .push((base_url_env.to_owned(), SecretString::from(route_url.clone())));
    }
    if let Some(api_key_env) = profile.api_key_env
        && let Some(token) = &gateway.token
    {
        out.env.push((api_key_env.to_owned(), token.clone()));
    }
    for &(key, val) in profile.extra_env {
        if !explicit_env.contains_key(key) {
            out.env
                .push((key.to_owned(), SecretString::from(val.to_owned())));
        }
    }
    if kind == AcpAgentKind::Codex && !has_codex_model_provider_override(existing_args) {
        out.extra_args = codex_gateway_config_args(&route_url);
    }
    out
}

/// Executes a single ACP prompt turn against a configured `AcpAgent` subprocess over `stdio`.
pub async fn execute_acp_turn(
    exec: &ExecCtx,
    ctx: Value,
    input: Value,
) -> anyhow::Result<Value> {
    let mut scrubber = crate::builtins::secrets::SecretScrubber::with_exec(exec);
    let res = execute_acp_turn_inner(exec, ctx, input, &mut scrubber).await;
    scrubber.scrub_outcome(res)
}

async fn execute_acp_turn_inner(
    exec: &ExecCtx,
    ctx: Value,
    input: Value,
    scrubber: &mut crate::builtins::secrets::SecretScrubber,
) -> anyhow::Result<Value> {
    register_daemon_token_redactions(scrubber);
    let privileges = ChildPrivilegeConfig::from_process_env()?;
    let gateway_cfg = AcpGatewayEnvConfig::from_process_env();

    let obj = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("`@starness/acp` input must be an object"))?;

    exec.check_budget_before_invoke()?;

    let agent = obj
        .get("agent")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("`@starness/acp` input missing `agent` record"))?;

    let prompt_text = obj
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("`@starness/acp` `prompt` must resolve to a `str`"))?;

    let context_block = render_state_context_block(&ctx, obj.get("context"));

    let protocol = agent
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("ACP");

    let command_prog = agent
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("AcpAgent missing `command`"))?;

    let args: Vec<String> = agent
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let model = agent.get("model").and_then(Value::as_str).unwrap_or("");
    let timeout_ms = agent
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(300_000);

    let session_cwd: PathBuf = match agent.get("cwd").and_then(Value::as_str) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let canonical_cwd = std::fs::canonicalize(&session_cwd).unwrap_or(session_cwd);
    let resolved_envs = crate::builtins::secrets::resolve_secret_string_map(
        agent.get("env").and_then(Value::as_object),
        scrubber,
    )?;
    let billing = parse_billing_mode_value(agent.get("billing"));
    let pricing_override = parse_model_pricing_value(agent.get("pricing"));
    let has_explicit_api_key_env = resolved_envs.keys().any(|k| {
        matches!(
            k.as_str(),
            "ANTHROPIC_API_KEY"
                | "OPENAI_API_KEY"
                | "OPENROUTER_API_KEY"
                | "GEMINI_API_KEY"
                | "GOOGLE_API_KEY"
        )
    });
    let config_map = agent.get("config").and_then(Value::as_object);
    let mcp_server = TurnMcpServer::start_if_configured(exec, &input).await?;
    let bridge_spec = mcp_server.as_ref().map(|s| s.launch_spec().clone());
    let agent_kind = detect_acp_agent_kind(protocol, command_prog, &args);
    let mut _gateway_proxy_guard: Option<crate::builtins::gateway_proxy::GatewayCredentialProxyGuard> =
        None;
    let mut gateway_routed = false;
    let gateway_injection = if let Some(kind) = agent_kind {
        let profile = kind.gateway_profile();
        let has_byok = profile
            .byok_env_keys
            .iter()
            .any(|key| resolved_envs.contains_key(*key));
        let upstream_base = gateway_cfg
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let child_home = resolve_child_home_dir(&privileges);
        let has_subscription = if billing == BillingMode::Auto {
            has_subscription_credentials(kind, child_home.as_deref(), &resolved_envs)
        } else {
            false
        };
        if should_use_acp_gateway(billing, has_byok, has_subscription, upstream_base.is_some()) {
            if billing == BillingMode::Auto {
                exec.report_progress(
                    ProgressKind::Log,
                    format!(
                        "routing {command_prog} via AI gateway (no subscription auth detected; set billing=\"subscription\" to disallow API fallback)"
                    ),
                );
            }
            let injection = if let (Some(upstream_base), Some(real_token)) =
                (upstream_base, &gateway_cfg.token)
            {
                // Shield `STARNESS_AI_GATEWAY_TOKEN` from the child process behind a per-turn
                // loopback proxy so a prompt-injected agent cannot exfiltrate workspace credentials.
                let proxy = crate::builtins::gateway_proxy::GatewayCredentialProxyGuard::spawn(
                    upstream_base,
                    real_token.clone(),
                    exec,
                )
                .await?;
                scrubber.register("STARNESS_ACP_TURN_TOKEN", proxy.turn_token());
                let proxied_cfg = AcpGatewayEnvConfig {
                    base_url: Some(proxy.base_url().to_owned()),
                    token: Some(proxy.turn_token().clone()),
                };
                let inj = build_acp_gateway_injection(kind, &proxied_cfg, &resolved_envs, &args);
                _gateway_proxy_guard = Some(proxy);
                inj
            } else {
                build_acp_gateway_injection(kind, &gateway_cfg, &resolved_envs, &args)
            };
            gateway_routed = !injection.env.is_empty() || !injection.extra_args.is_empty();
            injection
        } else {
            // Even when gateway routing is disabled (e.g. `billing = "subscription"` or local
            // subscription auth detected), preserve non-billing headless safety vars such as
            // `GEMINI_CLI_TRUST_WORKSPACE=true`.
            let mut non_gateway = AcpGatewayInjection::default();
            for &(key, val) in profile.extra_env {
                if !resolved_envs.contains_key(key) {
                    non_gateway
                        .env
                        .push((key.to_owned(), SecretString::from(val.to_owned())));
                }
            }
            non_gateway
        }
    } else {
        AcpGatewayInjection::default()
    };
    let effective_has_api_key_env = has_explicit_api_key_env || gateway_routed;

    match protocol {
        "CLAUDE_CLI" | "CODEX_CLI" | "AGY_CLI" => {
            // These CLIs return the whole answer at the end, so report it as one chunk.
            exec.report_progress(ProgressKind::Log, format!("running {command_prog} ({protocol})"));
            let combined_prompt = match &context_block {
                Some(block) => format!("{block}\n\n{prompt_text}"),
                None => prompt_text.to_owned(),
            };
            let mut result = if protocol == "AGY_CLI" {
                execute_agy_cli_turn(
                    command_prog,
                    &args,
                    &canonical_cwd,
                    model,
                    &resolved_envs,
                    config_map,
                    mcp_server.as_ref(),
                    privileges,
                    timeout_ms,
                    &combined_prompt,
                )
                .await
            } else if protocol == "CLAUDE_CLI" {
                execute_claude_cli_turn(
                    command_prog,
                    &args,
                    &canonical_cwd,
                    model,
                    &resolved_envs,
                    &gateway_injection,
                    config_map,
                    bridge_spec.as_ref(),
                    privileges,
                    timeout_ms,
                    &combined_prompt,
                )
                .await
            } else {
                execute_codex_cli_turn(
                    command_prog,
                    &args,
                    &canonical_cwd,
                    model,
                    &resolved_envs,
                    &gateway_injection,
                    config_map,
                    bridge_spec.as_ref(),
                    privileges,
                    timeout_ms,
                    &combined_prompt,
                )
                .await
            }?;
            if let Some(text) = result.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                exec.report_progress(ProgressKind::AgentText, text);
            }
            let artifacts = match mcp_server {
                Some(server) => server.finalize()?,
                None => serde_json::Map::new(),
            };
            if let Some(obj) = result.as_object_mut() {
                obj.insert("artifacts".to_owned(), Value::Object(artifacts));
            }
            extract_and_report_acp_usage(
                exec,
                protocol,
                command_prog,
                model,
                billing,
                pricing_override,
                effective_has_api_key_env,
                &mut result,
            )?;
            return Ok(result);
        }
        _ => {}
    }

    let permission_policy = AcpPermissionPolicy::from_agent_spec(agent)?;
    let mut cmd = Command::new(command_prog);
    apply_child_isolation(&mut cmd, privileges)?;
    cmd.args(&gateway_injection.extra_args)
        .args(&args)
        .current_dir(&canonical_cwd)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    for (k, val_str) in &gateway_injection.env {
        cmd.env(k, val_str.expose_secret());
    }
    for (k, val_str) in &resolved_envs {
        cmd.env(k, val_str.expose_secret());
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn ACP agent `{command_prog}`"))?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to open stdin pipe to ACP agent"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to open stdout pipe from ACP agent"))?;

    let config_map = agent.get("config").and_then(Value::as_object).cloned();

    let turn_fut = run_acp_client_session(
        exec,
        stdin,
        stdout,
        &canonical_cwd,
        model,
        config_map.as_ref(),
        permission_policy,
        mcp_server.as_ref(),
        context_block.as_deref(),
        prompt_text,
    );

    let mut result = tokio::time::timeout(Duration::from_millis(timeout_ms), turn_fut)
        .await
        .map_err(|_| anyhow::anyhow!("ACP agent `{command_prog}` timed out after {timeout_ms}ms"))??;

    let _ = child.kill().await;
    let artifacts = match mcp_server {
        Some(server) => server.finalize()?,
        None => serde_json::Map::new(),
    };
    if let Some(obj) = result.as_object_mut() {
        obj.insert("artifacts".to_owned(), Value::Object(artifacts));
    }
    extract_and_report_acp_usage(
        exec,
        protocol,
        command_prog,
        model,
        billing,
        pricing_override,
        effective_has_api_key_env,
        &mut result,
    )?;
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn execute_claude_cli_turn(
    command_prog: &str,
    extra_args: &[String],
    cwd: &Path,
    model: &str,
    env_map: &indexmap::IndexMap<String, secrecy::SecretString>,
    gateway_injection: &AcpGatewayInjection,
    config_map: Option<&serde_json::Map<String, Value>>,
    bridge_spec: Option<&BridgeLaunchSpec>,
    privileges: ChildPrivilegeConfig,
    timeout_ms: u64,
    prompt_text: &str,
) -> anyhow::Result<Value> {
    let mut cmd = Command::new(command_prog);
    apply_child_isolation(&mut cmd, privileges)?;
    cmd.arg("-p")
        .arg("--output-format=json")
        .arg("--permission-prompts=none")
        .arg(r#"--settings={"disableAllHooks":true,"preferredNotifChannel":"notifications_disabled"}"#)
        .args(extra_args)
        .current_dir(cwd)
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if !model.is_empty() {
        cmd.arg("--model").arg(model);
    }
    let raw_perm_mode = config_map
        .and_then(|cfg| cfg.get("permission_mode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let perm_mode = match raw_perm_mode.to_ascii_lowercase().as_str() {
        "read_only" | "read-only" | "readonly" => "plan",
        "deny_all" | "deny-all" => "deny_all",
        _ => raw_perm_mode,
    };

    if let Some(spec) = bridge_spec {
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        cmd.arg(format!("--mcp-config={}", spec.to_claude_mcp_config_json()))
            .arg("--strict-mcp-config");
        if perm_mode == "deny_all" {
            cmd.arg("--tools=")
                .arg("--allowedTools=mcp__starness__*");
        } else if perm_mode == "plan" {
            // Claude CLI's `--permission-mode plan` blocks all MCP tool calls (`isError` / denied).
            // Restrict built-in tools to read-only (`Read,Glob,Grep`) while allowing `mcp__starness__*`!
            cmd.arg("--tools=Read,Glob,Grep")
                .arg("--allowedTools=Read,Glob,Grep,mcp__starness__*");
        } else {
            cmd.arg("--allowedTools=mcp__starness__*");
            if !perm_mode.is_empty() {
                cmd.arg("--permission-mode").arg(perm_mode);
            }
        }
    } else if perm_mode == "deny_all" {
        cmd.arg("--tools=");
    } else if !perm_mode.is_empty() {
        cmd.arg("--permission-mode").arg(perm_mode);
    }
    for (k, val_str) in &gateway_injection.env {
        cmd.env(k, val_str.expose_secret());
    }
    for (k, val_str) in env_map {
        cmd.env(k, val_str.expose_secret());
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn Claude CLI `{command_prog}`"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(prompt_text.as_bytes()).await?;
        drop(stdin);
    }

    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("Claude CLI `{command_prog}` timed out after {timeout_ms}ms"))?
        .with_context(|| format!("failed waiting on Claude CLI `{command_prog}`"))?;

    let stdout_str = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr_str = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        let detail = if !stderr_str.trim().is_empty() {
            stderr_str.trim()
        } else {
            stdout_str.trim()
        };
        bail!("Claude CLI exited with {}: {detail}", output.status);
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(stdout_str.trim()) {
        if parsed.get("is_error").and_then(Value::as_bool) == Some(true) {
            let err_msg = parsed
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("Claude CLI reported error");
            bail!("Claude CLI error: {err_msg}");
        }
        let text = parsed
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let session_id = parsed
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return Ok(json!({
            "session_id": session_id,
            "stop_reason": "end_turn",
            "text": text,
            "result": parsed,
        }));
    }

    Ok(json!({
        "session_id": "",
        "stop_reason": "end_turn",
        "text": stdout_str.trim(),
        "result": {},
    }))
}

#[allow(clippy::too_many_arguments)]
async fn execute_codex_cli_turn(
    command_prog: &str,
    extra_args: &[String],
    cwd: &Path,
    model: &str,
    env_map: &indexmap::IndexMap<String, secrecy::SecretString>,
    gateway_injection: &AcpGatewayInjection,
    config_map: Option<&serde_json::Map<String, Value>>,
    bridge_spec: Option<&BridgeLaunchSpec>,
    privileges: ChildPrivilegeConfig,
    timeout_ms: u64,
    prompt_text: &str,
) -> anyhow::Result<Value> {
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let last_msg_file = std::env::temp_dir().join(format!(
        "starness_codex_out_{}_{}.txt",
        std::process::id(),
        uniq
    ));

    let mut cmd = Command::new(command_prog);
    apply_child_isolation(&mut cmd, privileges)?;
    cmd.arg("exec");
    if !extra_args.iter().any(|a| a == "--json") {
        cmd.arg("--json");
    }
    cmd.arg("-o")
        .arg(&last_msg_file)
        .args(&gateway_injection.extra_args)
        .args(extra_args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(spec) = bridge_spec {
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }
        cmd.args(spec.to_codex_cli_args());
    }
    if !model.is_empty() {
        cmd.arg("-m").arg(model);
    }
    if let Some(cfg) = config_map {
        let sandbox_mode = cfg
            .get("sandbox")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let pm = cfg
                    .get("permission_mode")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                if matches!(
                    pm.as_deref(),
                    Some("read_only" | "read-only" | "readonly" | "plan")
                ) {
                    Some("read-only")
                } else {
                    None
                }
            });
        if let Some(sandbox_mode) = sandbox_mode {
            cmd.arg("-s").arg(sandbox_mode);
        }
    }
    cmd.arg("-");

    for (k, val_str) in &gateway_injection.env {
        cmd.env(k, val_str.expose_secret());
    }
    for (k, val_str) in env_map {
        cmd.env(k, val_str.expose_secret());
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn Codex CLI `{command_prog}`"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(prompt_text.as_bytes()).await?;
        drop(stdin);
    }

    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output())
        .await
        .map_err(|_| {
            let _ = std::fs::remove_file(&last_msg_file);
            anyhow::anyhow!("Codex CLI `{command_prog}` timed out after {timeout_ms}ms")
        })?
        .with_context(|| format!("failed waiting on Codex CLI `{command_prog}`"))?;

    let last_msg = std::fs::read_to_string(&last_msg_file).unwrap_or_default();
    let _ = std::fs::remove_file(&last_msg_file);

    let stdout_str = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr_str = String::from_utf8_lossy(&output.stderr).into_owned();

    if !output.status.success() {
        let detail = if !stderr_str.trim().is_empty() {
            stderr_str.trim()
        } else {
            stdout_str.trim()
        };
        bail!("Codex CLI exited with {}: {detail}", output.status);
    }

    let text = if !last_msg.trim().is_empty() {
        last_msg.trim().to_owned()
    } else {
        stdout_str.trim().to_owned()
    };

    Ok(json!({
        "session_id": "",
        "stop_reason": "end_turn",
        "text": text,
        "result": {
            "stdout": stdout_str,
        },
    }))
}

/// `permissions.deny` overlay for `agy_agent(sandbox = "read-only")`: no file writes, shell, or MCP.
const AGY_READ_ONLY_SETTINGS: &str =
    r#"{"permissions":{"deny":["write_file(*)","command(*)","mcp(*)"]}}"#;

/// Runs Antigravity headless (`agy -p --output-format json`). `agy` cannot reach the turn MCP bridge
/// under the read-only deny list, so the sole `artifact_tool` schema is passed as `--json-schema` and
/// `structured_output` is validated and recorded through the same artifact path as an MCP call.
#[allow(clippy::too_many_arguments)]
async fn execute_agy_cli_turn(
    command_prog: &str,
    extra_args: &[String],
    cwd: &Path,
    model: &str,
    env_map: &indexmap::IndexMap<String, secrecy::SecretString>,
    config_map: Option<&serde_json::Map<String, Value>>,
    mcp_server: Option<&TurnMcpServer>,
    privileges: ChildPrivilegeConfig,
    timeout_ms: u64,
    prompt_text: &str,
) -> anyhow::Result<Value> {
    let artifact_tool = mcp_server.map(TurnMcpServer::structured_output_tool).transpose()?;

    let mut cmd = Command::new(command_prog);
    apply_child_isolation(&mut cmd, privileges)?;
    let sandbox = config_map
        .and_then(|cfg| cfg.get("sandbox"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if sandbox == "read-only" {
        cmd.arg("--sandbox").arg("--settings").arg(AGY_READ_ONLY_SETTINGS);
    }
    cmd.arg("--disable-slash-commands").arg("--output-format").arg("json");
    if let Some((_, schema)) = &artifact_tool {
        cmd.arg("--json-schema").arg(schema.to_string());
    }
    if !model.is_empty() {
        cmd.arg("--model").arg(model);
    }
    cmd.args(extra_args)
        .arg(format!("-p={prompt_text}"))
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, val_str) in env_map {
        cmd.env(k, val_str.expose_secret());
    }

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn Antigravity CLI `{command_prog}`"))?;
    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("Antigravity CLI `{command_prog}` timed out after {timeout_ms}ms"))?
        .with_context(|| format!("failed waiting on Antigravity CLI `{command_prog}`"))?;

    let stdout_str = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr_str = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let detail = if !stderr_str.trim().is_empty() {
            stderr_str.trim()
        } else {
            stdout_str.trim()
        };
        bail!("Antigravity CLI exited with {}: {detail}", output.status);
    }

    let parsed: Value = serde_json::from_str(stdout_str.trim())
        .context("Antigravity CLI did not print a JSON result (`--output-format json`)")?;
    let status = parsed.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "SUCCESS" {
        let err_msg = parsed.get("error").and_then(Value::as_str).unwrap_or("no error message");
        bail!("Antigravity CLI status `{status}`: {err_msg}");
    }
    if let (Some(server), Some((name, _))) = (mcp_server, &artifact_tool) {
        let structured = parsed
            .get("structured_output")
            .filter(|v| v.is_object())
            .ok_or_else(|| anyhow::anyhow!("Antigravity CLI returned no `structured_output` object for `{name}`"))?;
        server.submit_artifact(name, structured)?;
    }
    Ok(json!({
        "session_id": parsed.get("conversation_id").and_then(Value::as_str).unwrap_or(""),
        "stop_reason": "end_turn",
        "text": parsed.get("response").and_then(Value::as_str).unwrap_or("").trim(),
        "result": parsed,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn run_acp_client_session(
    exec: &ExecCtx,
    mut stdin: ChildStdin,
    stdout: ChildStdout,
    cwd: &Path,
    model: &str,
    config_map: Option<&serde_json::Map<String, Value>>,
    permission_policy: AcpPermissionPolicy,
    mcp_server: Option<&TurnMcpServer>,
    context_block: Option<&str>,
    prompt_text: &str,
) -> anyhow::Result<Value> {
    let bridge_spec = mcp_server.map(TurnMcpServer::launch_spec);
    let mut reader = BufReader::new(stdout).lines();
    let mut next_id: u64 = 1;
    let mut updates: Vec<Value> = Vec::new();
    let mut accumulated_text = String::new();

    // 1. `initialize`
    let init_id = next_id;
    next_id += 1;
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {
                        "readTextFile": permission_policy != AcpPermissionPolicy::DenyAll,
                        "writeTextFile": permission_policy == AcpPermissionPolicy::AutoApprove,
                    },
                    "terminal": false,
                },
                "clientInfo": {
                    "name": "starness",
                    "title": "Starness Statechart Engine",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            },
        }),
    )
    .await?;

    let _init_res = await_rpc_response(
        exec,
        init_id,
        &mut reader,
        &mut stdin,
        cwd,
        permission_policy,
        &mut accumulated_text,
        &mut updates,
    )
    .await
    .context("ACP `initialize` failed")?;

    // 2. `session/new`
    let new_sess_id = next_id;
    next_id += 1;
    let mcp_servers = match bridge_spec {
        Some(spec) => vec![spec.to_acp_mcp_server()],
        None => Vec::new(),
    };
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": new_sess_id,
            "method": "session/new",
            "params": {
                "cwd": cwd.to_string_lossy(),
                "mcpServers": mcp_servers,
            },
        }),
    )
    .await?;

    let sess_res = await_rpc_response(
        exec,
        new_sess_id,
        &mut reader,
        &mut stdin,
        cwd,
        permission_policy,
        &mut accumulated_text,
        &mut updates,
    )
    .await
    .context("ACP `session/new` failed")?;

    let session_id = sess_res
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("ACP `session/new` response missing `sessionId`: {sess_res}"))?
        .to_owned();

    // 3. `session/set_config_option` for `model` + any custom config options.
    if !model.is_empty() {
        let cfg_id = next_id;
        next_id += 1;
        send_jsonrpc(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": cfg_id,
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session_id,
                    "configId": "model",
                    "id": "model",
                    "value": model,
                },
            }),
        )
        .await?;
        if let Err(err) = await_rpc_response(
            exec,
            cfg_id,
            &mut reader,
            &mut stdin,
            cwd,
            permission_policy,
            &mut accumulated_text,
            &mut updates,
        )
        .await
        {
            let msg = format!("{err:#}");
            // Tolerate `-32601` (method not implemented), but surface invalid model errors (`-32602`).
            if !msg.contains("-32601") {
                return Err(err.context(format!("failed setting ACP model `{model}`")));
            }
        }
    }

    if let Some(cfg) = config_map {
        for (opt_id, opt_val) in cfg {
            if opt_id == "permission_mode" {
                continue;
            }
            if let Some(val_str) = opt_val.as_str() {
                let req_id = next_id;
                next_id += 1;
                send_jsonrpc(
                    &mut stdin,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "method": "session/set_config_option",
                        "params": {
                            "sessionId": session_id,
                            "configId": opt_id,
                            "id": opt_id,
                            "value": val_str,
                        },
                    }),
                )
                .await?;
                let _ = await_rpc_response(
                    exec,
                    req_id,
                    &mut reader,
                    &mut stdin,
                    cwd,
                    permission_policy,
                    &mut accumulated_text,
                    &mut updates,
                )
                .await;
            }
        }
    }

    // 4. `session/prompt`
    let prompt_req_id = next_id;
    next_id += 1;
    let mut prompt_blocks = Vec::with_capacity(2);
    if let Some(ctx_text) = context_block {
        prompt_blocks.push(json!({
            "type": "text",
            "text": ctx_text,
        }));
    }
    prompt_blocks.push(json!({
        "type": "text",
        "text": prompt_text,
    }));
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": prompt_req_id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": prompt_blocks,
            },
        }),
    )
    .await?;

    let mut prompt_res = await_rpc_response(
        exec,
        prompt_req_id,
        &mut reader,
        &mut stdin,
        cwd,
        permission_policy,
        &mut accumulated_text,
        &mut updates,
    )
    .await
    .context("ACP `session/prompt` failed")?;

    // If the agent yielded `end_turn` before calling required artifact tools (e.g. while waiting
    // on an internal backgrounded command), send one follow-up prompt in the same ACP session.
    if let Some(server) = mcp_server {
        let missing = server.missing_required_tools();
        if !missing.is_empty() {
            let followup_id = next_id;
            let reminder = format!(
                "You ended your turn before calling required artifact tool(s): {}. Finish any pending work and call them now.",
                missing.join(", ")
            );
            if send_jsonrpc(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": followup_id,
                    "method": "session/prompt",
                    "params": {
                        "sessionId": session_id,
                        "prompt": [{ "type": "text", "text": reminder }],
                    },
                }),
            )
            .await
            .is_ok()
                && let Ok(res2) = await_rpc_response(
                    exec,
                    followup_id,
                    &mut reader,
                    &mut stdin,
                    cwd,
                    permission_policy,
                    &mut accumulated_text,
                    &mut updates,
                )
                .await
            {
                prompt_res = res2;
            }
        }
    }

    let stop_reason = prompt_res
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn");

    Ok(json!({
        "session_id": session_id,
        "stop_reason": stop_reason,
        "text": accumulated_text,
        "updates": updates,
        "result": prompt_res,
    }))
}

async fn send_jsonrpc<W: AsyncWrite + Unpin>(writer: &mut W, msg: &Value) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn await_rpc_response<W: AsyncWrite + Unpin>(
    exec: &ExecCtx,
    expected_id: u64,
    reader: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    writer: &mut W,
    cwd: &Path,
    permission_policy: AcpPermissionPolicy,
    accumulated_text: &mut String,
    updates: &mut Vec<Value>,
) -> anyhow::Result<Value> {
    while let Some(line) = reader.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // 1. Notification from agent (`method` without `id`)
        if let Some(method) = msg.get("method").and_then(Value::as_str)
            && msg.get("id").is_none()
        {
            if method == "session/update"
                && let Some(params) = msg.get("params")
                && let Some(update) = params.get("update")
            {
                extract_chunk_text(update, accumulated_text);
                report_acp_update(exec, update);
                if let Some(kind) = update
                    .get("sessionUpdate")
                    .or_else(|| update.get("type"))
                    .and_then(Value::as_str)
                    && kind == "usage_update"
                {
                    let used = update.get("used").and_then(Value::as_u64).unwrap_or(0);
                    let usd = update
                        .get("cost")
                        .and_then(|c| {
                            let cur = c.get("currency").and_then(Value::as_str).unwrap_or("");
                            if cur.eq_ignore_ascii_case("USD") {
                                c.get("amount").and_then(Value::as_f64)
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0.0);
                    if let Some(violation) = exec.check_streaming_budget(used, usd) {
                        if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                            let _ = send_jsonrpc(
                                writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/cancel",
                                    "params": { "sessionId": sid },
                                }),
                            )
                            .await;
                        }
                        bail!("{}", violation.message);
                    }
                }
                updates.push(update.clone());
            }
            continue;
        }

        // 2. Agent-to-client request (`method` + `id`)
        if let (Some(method), Some(req_id)) = (msg.get("method").and_then(Value::as_str), msg.get("id"))
        {
            let reply =
                handle_agent_client_request(method, msg.get("params"), cwd, req_id, permission_policy)
                    .await;
            send_jsonrpc(writer, &reply).await?;
            continue;
        }

        // 3. Response matching `expected_id`
        if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
            if let Some(err) = msg.get("error") {
                bail!("ACP JSON-RPC error: {err}");
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    bail!("ACP agent closed stdout before responding to request id {expected_id}")
}

/// Extracts normalized token & cost usage from ACP / Claude CLI / Codex CLI responses,
/// resolves billing mode & pricing, records into the active [`UsageTracker`], and attaches
/// a normalized `"usage"` object onto `result`.
#[allow(clippy::too_many_arguments)]
fn extract_and_report_acp_usage(
    exec: &ExecCtx,
    protocol: &str,
    command_prog: &str,
    configured_model: &str,
    billing: BillingMode,
    pricing_override: Option<ModelPricing>,
    has_explicit_api_key_env: bool,
    result: &mut Value,
) -> anyhow::Result<()> {
    let (provider, model, tokens, reported_cost_usd) = match protocol {
        "CLAUDE_CLI" => extract_claude_cli_usage(result, configured_model),
        "CODEX_CLI" => extract_codex_cli_usage(result, configured_model),
        "AGY_CLI" => extract_agy_cli_usage(result, configured_model),
        _ => extract_acp_protocol_usage(result, command_prog, configured_model),
    };

    if tokens.is_zero() && reported_cost_usd.is_none() {
        return Ok(());
    }

    let resolved = PricingService::global().resolve_cost(
        DriverFamily::Acp,
        &provider,
        &model,
        None,
        has_explicit_api_key_env,
        billing,
        pricing_override,
        reported_cost_usd,
        &tokens,
    );
    exec.report_usage(UsageSample {
        provider: provider.clone(),
        model: model.clone(),
        billing: resolved.effective_billing,
        tokens,
        metered_cost_usd: resolved.metered_cost_usd,
        equivalent_cost_usd: resolved.equivalent_cost_usd,
        cost_source: resolved.source,
    })?;

    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "usage".to_owned(),
            json!({
                "input_tokens": tokens.input_tokens,
                "output_tokens": tokens.output_tokens,
                "total_tokens": tokens.total_tokens,
                "cached_tokens": tokens.cache_read_tokens,
                "cache_write_tokens": tokens.cache_write_tokens,
                "reasoning_tokens": tokens.reasoning_tokens,
                "reported_cost_usd": reported_cost_usd,
                "cost_usd": resolved.metered_cost_usd,
                "equivalent_cost_usd": resolved.equivalent_cost_usd,
                "cost_source": resolved.source,
                "billing": resolved.effective_billing,
            }),
        );
    }
    Ok(())
}

fn extract_claude_cli_usage(
    result: &Value,
    configured_model: &str,
) -> (String, String, TokenUsage, Option<f64>) {
    let raw = result.get("result").unwrap_or(&Value::Null);
    let usage_obj = raw.get("usage").and_then(Value::as_object);
    let raw_in = usage_obj
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage_obj
        .and_then(|u| u.get("cache_read_input_tokens"))
        .and_then(Value::as_u64);
    let cache_write = usage_obj
        .and_then(|u| u.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64);
    let out_tok = usage_obj
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // Anthropic `input_tokens` excludes cache reads and cache creation; normalize to inclusive.
    let inclusive_in = raw_in
        .saturating_add(cache_read.unwrap_or(0))
        .saturating_add(cache_write.unwrap_or(0));
    let tokens = TokenUsage {
        input_tokens: inclusive_in,
        output_tokens: out_tok,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: None,
        total_tokens: inclusive_in.saturating_add(out_tok),
    }
    .normalized();
    let reported_cost = raw
        .get("total_cost_usd")
        .or_else(|| raw.get("cost_usd"))
        .and_then(Value::as_f64);
    let model = raw
        .get("modelUsage")
        .and_then(Value::as_object)
        .and_then(|m| m.keys().next().cloned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if configured_model.is_empty() {
                "claude".to_owned()
            } else {
                configured_model.to_owned()
            }
        });
    ("anthropic".to_owned(), model, tokens, reported_cost)
}

fn extract_codex_cli_usage(
    result: &Value,
    configured_model: &str,
) -> (String, String, TokenUsage, Option<f64>) {
    let mut tokens = TokenUsage::default();
    if let Some(stdout) = result
        .get("result")
        .and_then(|r| r.get("stdout"))
        .and_then(Value::as_str)
    {
        for line in stdout.lines() {
            let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if let Some(u) = ev.get("usage").and_then(Value::as_object) {
                let inp = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let out = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cached = u.get("cached_input_tokens").and_then(Value::as_u64);
                let sample = TokenUsage {
                    input_tokens: inp,
                    output_tokens: out,
                    cache_read_tokens: cached,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    total_tokens: inp.saturating_add(out),
                }
                .normalized();
                tokens.add_assign(&sample);
            }
        }
    }
    let model = if configured_model.is_empty() {
        "codex".to_owned()
    } else {
        configured_model.to_owned()
    };
    ("openai".to_owned(), model, tokens, None)
}

fn extract_agy_cli_usage(
    result: &Value,
    configured_model: &str,
) -> (String, String, TokenUsage, Option<f64>) {
    let usage = result.get("result").and_then(|r| r.get("usage"));
    let field = |k: &str| usage.and_then(|u| u.get(k)).and_then(Value::as_u64);
    let inp = field("input_tokens").unwrap_or(0);
    let out = field("output_tokens").unwrap_or(0);
    let tokens = TokenUsage {
        input_tokens: inp,
        output_tokens: out,
        cache_read_tokens: field("cache_read_tokens"),
        cache_write_tokens: None,
        reasoning_tokens: field("thinking_tokens"),
        total_tokens: field("total_tokens").unwrap_or(inp.saturating_add(out)),
    }
    .normalized();
    let model = if configured_model.is_empty() { "agy" } else { configured_model };
    ("google".to_owned(), model.to_owned(), tokens, None)
}

fn extract_acp_protocol_usage(
    result: &Value,
    command_prog: &str,
    configured_model: &str,
) -> (String, String, TokenUsage, Option<f64>) {
    let mut tokens = TokenUsage::default();
    let mut reported_cost_usd: Option<f64> = None;

    // 1. Draft `PromptResponse.usage` (`inputTokens`, `outputTokens`, `thoughtTokens`, `cachedReadTokens`, `totalTokens`).
    if let Some(u) = result
        .get("result")
        .and_then(|r| r.get("usage"))
        .and_then(Value::as_object)
    {
        let inp = u
            .get("inputTokens")
            .or_else(|| u.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let out = u
            .get("outputTokens")
            .or_else(|| u.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached = u
            .get("cachedReadTokens")
            .or_else(|| u.get("cached_tokens"))
            .and_then(Value::as_u64);
        let reasoning = u
            .get("thoughtTokens")
            .or_else(|| u.get("reasoning_tokens"))
            .and_then(Value::as_u64);
        let total = u
            .get("totalTokens")
            .or_else(|| u.get("total_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(inp.saturating_add(out));
        tokens = TokenUsage {
            input_tokens: inp,
            output_tokens: out,
            cache_read_tokens: cached,
            cache_write_tokens: None,
            reasoning_tokens: reasoning,
            total_tokens: total,
        }
        .normalized();
    }

    // 2. Stabilized `session/update` `usage_update` notifications (`used`, `size`, `cost`).
    if let Some(updates) = result.get("updates").and_then(Value::as_array) {
        let mut max_used: u64 = 0;
        for upd in updates {
            let kind = upd
                .get("sessionUpdate")
                .or_else(|| upd.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if kind != "usage_update" {
                continue;
            }
            if let Some(used) = upd.get("used").and_then(Value::as_u64) {
                max_used = max_used.max(used);
            }
            if let Some(cost) = upd.get("cost").and_then(Value::as_object) {
                let currency = cost.get("currency").and_then(Value::as_str).unwrap_or("");
                if currency.eq_ignore_ascii_case("USD")
                    && let Some(amt) = cost.get("amount").and_then(Value::as_f64)
                {
                    reported_cost_usd = Some(amt);
                }
            }
        }
        if tokens.is_zero() && max_used > 0 {
            tokens = TokenUsage {
                input_tokens: max_used,
                output_tokens: 0,
                total_tokens: max_used,
                ..TokenUsage::default()
            };
        }
    }

    let model = if configured_model.is_empty() {
        command_prog.to_owned()
    } else {
        configured_model.to_owned()
    };
    ("acp".to_owned(), model, tokens, reported_cost_usd)
}

/// Forwards one ACP `session/update` as trace progress (agent text, thoughts, tool calls, plans).
fn report_acp_update(exec: &ExecCtx, update: &Value) {
    if !exec.progress_enabled() {
        return;
    }
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let content_text = || {
        update
            .get("content")
            .and_then(|c| c.get("text"))
            .or_else(|| update.get("text"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    match kind {
        "agent_message_chunk" | "message_chunk" | "" => {
            if let Some(t) = content_text() {
                exec.report_progress(ProgressKind::AgentText, t);
            }
        }
        "agent_thought_chunk" => {
            if let Some(t) = content_text() {
                exec.report_progress(ProgressKind::AgentThought, t);
            }
        }
        "tool_call" | "tool_call_update" => {
            let title = update.get("title").and_then(Value::as_str).unwrap_or("");
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            let id = update.get("toolCallId").and_then(Value::as_str).unwrap_or("");
            let label = if title.is_empty() { id } else { title };
            let chunk = if status.is_empty() {
                label.to_owned()
            } else {
                format!("{label} [{status}]")
            };
            exec.report_progress(ProgressKind::ToolCall, chunk);
        }
        "plan" => {
            let entries = update
                .get("entries")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|e| {
                            let content = e.get("content").and_then(Value::as_str)?;
                            let status = e.get("status").and_then(Value::as_str).unwrap_or("");
                            Some(format!("- [{status}] {content}"))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            exec.report_progress(ProgressKind::Plan, entries);
        }
        _ => {}
    }
}

fn extract_chunk_text(update: &Value, out: &mut String) {
    let update_kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    if matches!(update_kind, "agent_message_chunk" | "message_chunk" | "") {
        if let Some(text) = update
            .get("content")
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
        {
            out.push_str(text);
        } else if let Some(text) = update.get("text").and_then(Value::as_str) {
            out.push_str(text);
        }
    }
}

fn is_read_only_permission_request(params: Option<&Value>) -> bool {
    let kind = params
        .and_then(|p| p.get("toolCall"))
        .and_then(|tc| tc.get("kind"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    matches!(kind.as_deref(), Some("read" | "search" | "think"))
}

fn select_permission_option<'a>(params: Option<&'a Value>, preferred_kinds: &[&str]) -> Option<&'a str> {
    let opts = params
        .and_then(|p| p.get("options"))
        .and_then(Value::as_array)?;
    for preferred in preferred_kinds {
        if let Some(opt) = opts.iter().find(|o| {
            o.get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| k.trim().eq_ignore_ascii_case(preferred))
        }) && let Some(id) = opt
            .get("optionId")
            .or_else(|| opt.get("id"))
            .and_then(Value::as_str)
        {
            return Some(id);
        }
    }
    None
}

fn permission_outcome_response(req_id: &Value, outcome: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": { "outcome": outcome }
    })
}

async fn handle_agent_client_request(
    method: &str,
    params: Option<&Value>,
    cwd: &Path,
    req_id: &Value,
    permission_policy: AcpPermissionPolicy,
) -> Value {
    match method {
        "fs/read_text_file" => {
            if permission_policy == AcpPermissionPolicy::DenyAll {
                return jsonrpc_err(
                    req_id,
                    -32001,
                    "fs/read_text_file denied by ACP permission policy",
                );
            }
            let Some(path_str) = params.and_then(|p| p.get("path")).and_then(Value::as_str) else {
                return jsonrpc_err(req_id, -32602, "missing `path`");
            };
            match resolve_scoped_path(cwd, path_str) {
                Ok(resolved) => match std::fs::read_to_string(&resolved) {
                    Ok(content) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "content": content },
                    }),
                    Err(e) => jsonrpc_err(req_id, -32000, &format!("failed reading file: {e}")),
                },
                Err(e) => jsonrpc_err(req_id, -32001, &e),
            }
        }
        "fs/write_text_file" => {
            if permission_policy != AcpPermissionPolicy::AutoApprove {
                return jsonrpc_err(
                    req_id,
                    -32001,
                    "fs/write_text_file denied by ACP permission policy",
                );
            }
            let Some(path_str) = params.and_then(|p| p.get("path")).and_then(Value::as_str) else {
                return jsonrpc_err(req_id, -32602, "missing `path`");
            };
            let content = params
                .and_then(|p| p.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match resolve_scoped_path(cwd, path_str) {
                Ok(resolved) => {
                    if let Some(parent) = resolved.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    match std::fs::write(&resolved, content) {
                        Ok(()) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {},
                        }),
                        Err(e) => jsonrpc_err(req_id, -32000, &format!("failed writing file: {e}")),
                    }
                }
                Err(e) => jsonrpc_err(req_id, -32001, &e),
            }
        }
        "terminal/create" => {
            if permission_policy != AcpPermissionPolicy::AutoApprove {
                return jsonrpc_err(
                    req_id,
                    -32001,
                    "terminal/create denied by ACP permission policy",
                );
            }
            jsonrpc_err(req_id, -32601, &format!("unsupported client method `{method}`"))
        }
        "session/request_permission" => {
            let allow_request = match permission_policy {
                AcpPermissionPolicy::AutoApprove => true,
                AcpPermissionPolicy::ReadOnly => is_read_only_permission_request(params),
                AcpPermissionPolicy::DenyAll => false,
            };
            if allow_request {
                let option_id = select_permission_option(params, &["allow_once", "allow", "allow_always"]).or_else(|| {
                    if permission_policy == AcpPermissionPolicy::AutoApprove {
                        params
                            .and_then(|p| p.get("options"))
                            .and_then(Value::as_array)
                            .and_then(|opts| opts.first())
                            .and_then(|o| o.get("optionId").or_else(|| o.get("id")))
                            .and_then(Value::as_str)
                            .or(Some("allow"))
                    } else {
                        None
                    }
                });
                let outcome = match option_id {
                    Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                    None => json!({ "outcome": "cancelled" }),
                };
                return permission_outcome_response(req_id, outcome);
            }
            let reject_opt =
                select_permission_option(params, &["reject_once", "reject_always", "reject", "deny"]);
            let outcome = match reject_opt {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => json!({ "outcome": "cancelled" }),
            };
            permission_outcome_response(req_id, outcome)
        }
        _ => jsonrpc_err(req_id, -32601, &format!("unsupported client method `{method}`")),
    }
}

fn resolve_scoped_path(cwd: &Path, requested: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(requested);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    let canonical_root = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    // For new files that don't exist yet, canonicalize parent.
    let check_path = if joined.exists() {
        std::fs::canonicalize(&joined).map_err(|e| e.to_string())?
    } else if let Some(parent) = joined.parent() {
        let canon_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        canon_parent.join(joined.file_name().unwrap_or_default())
    } else {
        joined.clone()
    };

    if !check_path.starts_with(&canonical_root) {
        return Err(format!(
            "path `{}` is outside session cwd `{}`",
            check_path.display(),
            canonical_root.display()
        ));
    }
    Ok(check_path)
}

fn jsonrpc_err(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

// =============================================================================================
// Upward ACP v1 Agent Server (`starness acp <workflow.star>`)
// =============================================================================================

struct SessionState {
    _cwd: PathBuf,
    config: HashMap<String, String>,
    actor: Option<StarnessActor>,
}

/// Serves a [`CompiledChart`] over `reader`/`writer` (`stdio`) as a compliant ACP v1 Agent.
///
/// Each `session/prompt` turn injects the prompt text into context (`prompt` or `task` field if
/// present) / dispatches a `PROMPT` event, spawns a [`StarnessActor`] with all built-in drivers
/// enabled, streams state transitions via `session/update`, and supports `session/cancel`.
pub async fn serve_chart_as_acp_agent<R, W>(
    chart: CompiledChart,
    reader: R,
    mut writer: W,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    let mut sessions: HashMap<String, SessionState> = HashMap::new();
    let mut session_seq: u64 = 0;

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                send_jsonrpc(
                    &mut writer,
                    &jsonrpc_err(&Value::Null, -32700, &format!("parse error: {err}")),
                )
                .await?;
                continue;
            }
        };

        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let req_id = msg.get("id").cloned();
        let params = msg.get("params");

        match method {
            "initialize" => {
                if let Some(id) = req_id {
                    let title = chart
                        .ir
                        .description
                        .clone()
                        .unwrap_or_else(|| format!("Starness ({})", chart.ir.id));
                    send_jsonrpc(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": {
                                    "loadSession": false,
                                    "promptCapabilities": {},
                                },
                                "agentInfo": {
                                    "name": chart.ir.id,
                                    "title": title,
                                    "version": env!("CARGO_PKG_VERSION"),
                                },
                                "authMethods": [],
                            }
                        }),
                    )
                    .await?;
                }
            }
            "session/new" => {
                if let Some(id) = req_id {
                    session_seq += 1;
                    let session_id = format!("sess_{session_seq}");
                    let cwd = params
                        .and_then(|p| p.get("cwd"))
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
                    sessions.insert(
                        session_id.clone(),
                        SessionState {
                            _cwd: cwd,
                            config: HashMap::new(),
                            actor: None,
                        },
                    );
                    send_jsonrpc(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": session_id,
                                "configOptions": [],
                            }
                        }),
                    )
                    .await?;
                }
            }
            "session/set_config_option" => {
                if let Some(id) = req_id {
                    if let (Some(sess_id), Some(opt_id), Some(val)) = (
                        params.and_then(|p| p.get("sessionId")).and_then(Value::as_str),
                        params
                            .and_then(|p| p.get("configId").or_else(|| p.get("id")))
                            .and_then(Value::as_str),
                        params.and_then(|p| p.get("value")).and_then(Value::as_str),
                    ) && let Some(sess) = sessions.get_mut(sess_id)
                    {
                        sess.config.insert(opt_id.to_owned(), val.to_owned());
                    }
                    send_jsonrpc(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "configOptions": [] },
                        }),
                    )
                    .await?;
                }
            }
            "session/prompt" => {
                let Some(id) = req_id else {
                    continue;
                };
                let session_id = params
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                    .unwrap_or("sess_1")
                    .to_owned();
                let prompt_text = extract_prompt_blocks(params);

                let session = sessions.entry(session_id.clone()).or_insert_with(|| {
                    SessionState {
                        _cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                        config: HashMap::new(),
                        actor: None,
                    }
                });

                match execute_chart_prompt_turn(
                    &chart,
                    &session_id,
                    &prompt_text,
                    &mut session.actor,
                    &mut lines,
                    &mut writer,
                )
                .await
                {
                    Ok(stop_reason) => {
                        send_jsonrpc(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "stopReason": stop_reason,
                                }
                            }),
                        )
                        .await?;
                    }
                    Err(err) => {
                        send_jsonrpc(
                            &mut writer,
                            &jsonrpc_err(&id, -32000, &format!("{err:#}")),
                        )
                        .await?;
                    }
                }
            }
            "session/cancel" => {
                // Idle cancel notification outside an active `session/prompt` turn; ignore cleanly.
            }
            _ => {
                if let Some(id) = req_id {
                    send_jsonrpc(
                        &mut writer,
                        &jsonrpc_err(&id, -32601, &format!("method `{method}` not found")),
                    )
                    .await?;
                }
            }
        }
    }

    Ok(())
}

fn extract_prompt_blocks(params: Option<&Value>) -> String {
    let Some(blocks) = params.and_then(|p| p.get("prompt")).and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for b in blocks {
        if let Some(t) = b.get("text").and_then(Value::as_str) {
            parts.push(t);
        }
    }
    parts.join("\n")
}

async fn send_agent_chunk<W: AsyncWrite + Unpin>(
    writer: &mut W,
    session_id: &str,
    text: &str,
) -> anyhow::Result<()> {
    send_jsonrpc(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "type": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": text,
                    }
                }
            }
        }),
    )
    .await
}

fn build_acp_chart_input(chart: &CompiledChart, prompt_text: &str) -> Option<Value> {
    if let Some(props) = chart
        .ir
        .schema
        .input
        .as_ref()
        .and_then(|s| s.json_schema.get("properties"))
        .and_then(Value::as_object)
    {
        if props.contains_key("prompt") {
            return Some(json!({ "prompt": prompt_text }));
        }
        if props.contains_key("task") {
            return Some(json!({ "task": prompt_text }));
        }
    }
    None
}

async fn execute_chart_prompt_turn<R, W>(
    base_chart: &CompiledChart,
    session_id: &str,
    prompt_text: &str,
    session_actor: &mut Option<StarnessActor>,
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
) -> anyhow::Result<&'static str>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let reused_live = session_actor
        .as_ref()
        .is_some_and(|a| !a.is_done() && a.subscribe().borrow().status() == Status::Running);

    let actor = if reused_live {
        session_actor.take().expect("checked Some above")
    } else {
        if let Some(prev) = session_actor.take() {
            prev.stop().await;
        }
        let mut turn_chart = base_chart.clone();
        if turn_chart.context_init_callable.is_some() || turn_chart.input_record_type.is_some() {
            let raw_input = build_acp_chart_input(&turn_chart, prompt_text);
            turn_chart.ir.context =
                crate::eval_initial_context_for_input(&turn_chart, raw_input.as_ref())?;
        } else if let Value::Object(ctx_map) = &mut turn_chart.ir.context {
            if ctx_map.contains_key("prompt") {
                ctx_map.insert("prompt".to_owned(), Value::String(prompt_text.to_owned()));
            } else if ctx_map.contains_key("task") {
                ctx_map.insert("task".to_owned(), Value::String(prompt_text.to_owned()));
            }
        }
        StarnessActor::spawn(&turn_chart, HostCallbacks::with_builtins())?
    };
    let mut rx = actor.subscribe();

    // Dispatch `PROMPT` to advance a live multi-turn session or an initial state listening on `PROMPT`.
    if !actor.is_done() {
        let _ = actor
            .send_with_payload("PROMPT", json!({ "text": prompt_text }))
            .await;
    }

    let mut last_states: Vec<String> = Vec::new();

    loop {
        let view = rx.borrow_and_update().clone();
        if view.state_ids != last_states {
            last_states.clone_from(&view.state_ids);
            let active = actor.active_states().join(", ");
            send_agent_chunk(writer, session_id, &format!("[{}] -> {}\n", base_chart.ir.id, active))
                .await?;
        }

        if view.status() != Status::Running {
            if let Some(err_msg) = view.error() {
                bail!("statechart `{}` errored: {err_msg}", base_chart.ir.id);
            }
            let final_ctx = actor.context().await.unwrap_or(Value::Null);
            let output = view.output();
            let summary = if let Some(s) = output.as_str() {
                s.to_owned()
            } else if let Some(s) = output.get("text").and_then(Value::as_str) {
                s.to_owned()
            } else if !output.is_null() {
                output.to_string()
            } else if let Some(s) = final_ctx.get("result").and_then(Value::as_str) {
                s.to_owned()
            } else {
                final_ctx.to_string()
            };
            send_agent_chunk(writer, session_id, &summary).await?;
            actor.stop().await;
            return Ok("end_turn");
        }

        if view.in_flight_invokes == 0
            && !crate::active_states_have_autonomous_work(&base_chart.ir, &actor.active_states())
        {
            let ctx = actor.context().await.unwrap_or(Value::Null);
            let summary = if let Some(s) = ctx.get("result").and_then(Value::as_str) {
                s.to_owned()
            } else {
                ctx.to_string()
            };
            send_agent_chunk(writer, session_id, &summary).await?;
            *session_actor = Some(actor);
            return Ok("end_turn");
        }

        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return Ok("end_turn");
                }
            }
            maybe_line = lines.next_line() => {
                if let Ok(Some(line)) = maybe_line
                    && let Ok(msg) = serde_json::from_str::<Value>(line.trim())
                    && msg.get("method").and_then(Value::as_str) == Some("session/cancel")
                {
                    actor.stop().await;
                    return Ok("cancelled");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn multi_turn_acp_session_preserves_actor_context_across_turns() {
        let src = r#"
Ctx = record(
    turns = field(int, 0),
    history = field(str, ""),
    result = field(str, ""),
)
S = state_space("ready", "done")

def handle_prompt(ctx: Ctx, ev: dict) -> Ctx:
    text = ev["text"]
    next_turns = ctx.turns + 1
    next_hist = text if ctx.history == "" else ctx.history + ";" + text
    return update(ctx, turns = next_turns, history = next_hist, result = str(next_turns) + ":" + next_hist)

chart = statechart(
    id = "chat_agent",
    initial = S.ready,
    context = Ctx(),
    states = {
        S.ready: state(
            on = [
                transition(event = "PROMPT", target = S.ready, assign = handle_prompt),
                transition(event = "CLOSE", target = S.done),
            ],
        ),
        S.done: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("chat.star", src, Some("chart"))
            .expect("chat chart compiles");

        let input = [
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"."}}).to_string(),
            json!({
                "jsonrpc":"2.0","id":2,"method":"session/prompt",
                "params":{"sessionId":"sess_1","prompt":[{"type":"text","text":"first"}]}
            })
            .to_string(),
            json!({
                "jsonrpc":"2.0","id":3,"method":"session/prompt",
                "params":{"sessionId":"sess_1","prompt":[{"type":"text","text":"second"}]}
            })
            .to_string(),
        ]
        .join("\n")
            + "\n";

        let mut output = Vec::new();
        serve_chart_as_acp_agent(chart, input.as_bytes(), &mut output)
            .await
            .expect("acp server should exit cleanly");
        let text = String::from_utf8(output).expect("utf8 output");
        assert!(
            text.contains("1:first"),
            "expected first turn reply in output:\n{text}"
        );
        assert!(
            text.contains("2:first;second"),
            "expected preserved multi-turn history in output:\n{text}"
        );
    }

    #[tokio::test]
    async fn multi_turn_acp_agent_over_duplex_streams_handles_init_turns_and_cancel() {
        let src = r#"
Ctx = record(
    turns = field(int, 0),
    history = field(str, ""),
    result = field(str, ""),
)
S = state_space("ready", "waiting", "done")

def handle_prompt(ctx: Ctx, ev: dict) -> Ctx:
    text = ev["text"]
    next_turns = ctx.turns + 1
    next_hist = text if ctx.history == "" else ctx.history + ";" + text
    return update(ctx, turns = next_turns, history = next_hist, result = str(next_turns) + ":" + next_hist)

chart = statechart(
    id = "duplex_agent",
    initial = S.ready,
    context = Ctx(),
    states = {
        S.ready: state(
            on = [
                transition(
                    event = "PROMPT",
                    guard = lambda _ctx, ev: ev["text"] == "slow",
                    target = S.waiting,
                ),
                transition(event = "PROMPT", target = S.ready, assign = handle_prompt),
                transition(event = "CLOSE", target = S.done),
            ],
        ),
        S.waiting: state(
            after = [after(delay = 30000, target = S.ready)],
        ),
        S.done: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("duplex.star", src, Some("chart"))
            .expect("duplex chart compiles");

        let (client_tx, srv_rx) = tokio::io::duplex(64 * 1024);
        let (srv_tx, client_rx) = tokio::io::duplex(64 * 1024);

        let server_task = tokio::spawn(serve_chart_as_acp_agent(chart, srv_rx, srv_tx));

        let mut writer = client_tx;
        let mut reader = BufReader::new(client_rx).lines();

        async fn send_line(w: &mut tokio::io::DuplexStream, v: &Value) {
            let mut s = serde_json::to_string(v).unwrap();
            s.push('\n');
            w.write_all(s.as_bytes()).await.expect("write jsonrpc");
            w.flush().await.expect("flush jsonrpc");
        }

        async fn recv_until_id(
            lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
            want_id: i64,
        ) -> (Vec<String>, Value) {
            let mut chunks = Vec::new();
            loop {
                let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                    .await
                    .expect("timed out waiting for JSON-RPC response")
                    .expect("read error")
                    .expect("unexpected EOF from ACP server");
                let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC message");
                if msg.get("id").and_then(Value::as_i64) == Some(want_id) {
                    return (chunks, msg);
                }
                if msg.get("method").and_then(Value::as_str) == Some("session/update")
                    && let Some(text) = msg
                        .pointer("/params/update/content/text")
                        .and_then(Value::as_str)
                {
                    chunks.push(text.to_owned());
                }
            }
        }

        // 1. initialize
        send_line(
            &mut writer,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        )
        .await;
        let (_, init_resp) = recv_until_id(&mut reader, 1).await;
        assert_eq!(init_resp["result"]["protocolVersion"], 1);
        assert_eq!(init_resp["result"]["agentInfo"]["name"], "duplex_agent");

        // 2. session/new
        send_line(
            &mut writer,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "."}}),
        )
        .await;
        let (_, new_resp) = recv_until_id(&mut reader, 2).await;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId string")
            .to_owned();

        // 3. session/prompt turn 1
        send_line(
            &mut writer,
            &json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "alpha"}]}
            }),
        )
        .await;
        let (chunks1, resp1) = recv_until_id(&mut reader, 3).await;
        assert_eq!(resp1["result"]["stopReason"], "end_turn");
        assert!(
            chunks1.iter().any(|c| c.contains("1:alpha")),
            "expected turn 1 result in chunks: {chunks1:?}"
        );

        // 4. session/prompt turn 2 on same sessionId
        send_line(
            &mut writer,
            &json!({
                "jsonrpc": "2.0", "id": 4, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "beta"}]}
            }),
        )
        .await;
        let (chunks2, resp2) = recv_until_id(&mut reader, 4).await;
        assert_eq!(resp2["result"]["stopReason"], "end_turn");
        assert!(
            chunks2.iter().any(|c| c.contains("2:alpha;beta")),
            "expected turn 2 accumulated state in chunks: {chunks2:?}"
        );

        // 5. Enter autonomous waiting state, then send session/cancel and verify clean cancellation.
        send_line(
            &mut writer,
            &json!({
                "jsonrpc": "2.0", "id": 5, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "slow"}]}
            }),
        )
        .await;
        // Wait until the server announces entering `waiting`.
        loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), reader.next_line())
                .await
                .expect("timed out waiting for waiting chunk")
                .expect("read error")
                .expect("unexpected EOF");
            if line.contains("waiting") {
                break;
            }
        }
        send_line(
            &mut writer,
            &json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session_id}
            }),
        )
        .await;
        let (_, cancel_resp) = recv_until_id(&mut reader, 5).await;
        assert_eq!(cancel_resp["result"]["stopReason"], "cancelled");

        // Close client stream so server exits cleanly.
        drop(writer);
        server_task
            .await
            .expect("acp server join")
            .expect("acp server clean exit");
    }

    #[tokio::test]
    async fn acp_server_respawns_after_final_state_and_survives_malformed_json_and_unknown_method() {
        let src = r#"
In = record(prompt = field(str, ""))
Ctx = record(prompt = field(str, ""), seen = field(str, ""))
S = state_space("ready", "done")
chart = statechart(
    id = "oneshot_typed",
    input = In,
    context = lambda inp: Ctx(prompt = inp.prompt, seen = "init:" + inp.prompt),
    initial = S.ready,
    states = {
        S.ready: state(
            always = [outcome(target = S.done)],
        ),
        S.done: final_state(output = lambda ctx: {"text": ctx.seen}),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("oneshot.star", src, Some("chart"))
            .expect("oneshot typed chart compiles");

        let (mut writer, srv_rx) = tokio::io::duplex(64 * 1024);
        let (srv_tx, client_rx) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(serve_chart_as_acp_agent(chart, srv_rx, srv_tx));
        let mut reader = BufReader::new(client_rx).lines();

        async fn send_raw(w: &mut tokio::io::DuplexStream, line: &str) {
            w.write_all(line.as_bytes()).await.expect("write raw");
            w.write_all(b"\n").await.expect("write nl");
            w.flush().await.expect("flush raw");
        }
        async fn send_json(w: &mut tokio::io::DuplexStream, v: &Value) {
            send_raw(w, &serde_json::to_string(v).unwrap()).await;
        }
        async fn recv_until_id_opt(
            lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
            want_id: Option<i64>,
        ) -> (Vec<String>, Value) {
            let mut chunks = Vec::new();
            loop {
                let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                    .await
                    .expect("timed out waiting for ACP response")
                    .expect("read error")
                    .expect("unexpected EOF");
                let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
                let msg_id = msg.get("id").and_then(Value::as_i64);
                if want_id.is_some() && msg_id == want_id {
                    return (chunks, msg);
                }
                if want_id.is_none() && msg.get("error").is_some() {
                    return (chunks, msg);
                }
                if msg.get("method").and_then(Value::as_str) == Some("session/update")
                    && let Some(text) = msg
                        .pointer("/params/update/content/text")
                        .and_then(Value::as_str)
                {
                    chunks.push(text.to_owned());
                }
            }
        }

        // 1. initialize + malformed JSON + unknown method must not kill the session.
        send_json(
            &mut writer,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        )
        .await;
        let (_, init_resp) = recv_until_id_opt(&mut reader, Some(1)).await;
        assert_eq!(init_resp["result"]["agentInfo"]["name"], "oneshot_typed");

        send_raw(&mut writer, "{ this is not valid json").await;
        let (_, parse_err) = recv_until_id_opt(&mut reader, None).await;
        assert!(parse_err.get("error").is_some(), "expected parse error: {parse_err}");

        send_json(
            &mut writer,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "nonexistent/method", "params": {}}),
        )
        .await;
        let (_, method_err) = recv_until_id_opt(&mut reader, Some(2)).await;
        assert!(method_err.get("error").is_some(), "expected method error: {method_err}");

        // 2. session/new
        send_json(
            &mut writer,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "session/new", "params": {"cwd": "."}}),
        )
        .await;
        let (_, new_resp) = recv_until_id_opt(&mut reader, Some(3)).await;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();

        // 3. Turn 1 hits Final state (`done`) using typed `input` initializer.
        send_json(
            &mut writer,
            &json!({
                "jsonrpc": "2.0", "id": 4, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "first"}]}
            }),
        )
        .await;
        let (chunks1, resp1) = recv_until_id_opt(&mut reader, Some(4)).await;
        assert_eq!(resp1["result"]["stopReason"], "end_turn");
        assert!(
            chunks1.iter().any(|c| c.contains("init:first")),
            "expected turn 1 typed-input output in {chunks1:?}"
        );

        // 4. Turn 2 on SAME sessionId respawns cleanly after Turn 1 hit Final!
        send_json(
            &mut writer,
            &json!({
                "jsonrpc": "2.0", "id": 5, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "second"}]}
            }),
        )
        .await;
        let (chunks2, resp2) = recv_until_id_opt(&mut reader, Some(5)).await;
        assert_eq!(resp2["result"]["stopReason"], "end_turn");
        assert!(
            chunks2.iter().any(|c| c.contains("init:second")),
            "expected turn 2 respawned output in {chunks2:?}"
        );

        drop(writer);
        server_task
            .await
            .expect("acp server join")
            .expect("acp server clean exit");
    }

    #[tokio::test]
    async fn enforces_acp_permission_policy_on_requests_and_writes() {
        let dir = std::env::temp_dir().join(format!(
            "starness_acp_perm_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let target = dir.join("note.txt");
        let target_str = target.to_string_lossy().into_owned();

        let write_params = json!({ "path": target_str, "content": "hello" });
        let req_id = json!(7);

        let deny_write = handle_agent_client_request(
            "fs/write_text_file",
            Some(&write_params),
            &dir,
            &req_id,
            AcpPermissionPolicy::DenyAll,
        )
        .await;
        assert_eq!(deny_write["error"]["code"], -32001);
        assert!(!target.exists());

        let ro_write = handle_agent_client_request(
            "fs/write_text_file",
            Some(&write_params),
            &dir,
            &req_id,
            AcpPermissionPolicy::ReadOnly,
        )
        .await;
        assert_eq!(ro_write["error"]["code"], -32001);
        assert!(!target.exists());

        let ro_term = handle_agent_client_request(
            "terminal/create",
            Some(&json!({ "command": "rm -rf /" })),
            &dir,
            &req_id,
            AcpPermissionPolicy::ReadOnly,
        )
        .await;
        assert_eq!(ro_term["error"]["code"], -32001);

        let auto_write = handle_agent_client_request(
            "fs/write_text_file",
            Some(&write_params),
            &dir,
            &req_id,
            AcpPermissionPolicy::AutoApprove,
        )
        .await;
        assert!(auto_write["error"].is_null(), "unexpected error: {auto_write}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");

        let edit_perm = json!({
            "toolCall": { "kind": "edit", "title": "Write file" },
            "options": [
                { "optionId": "allow_once", "kind": "allow_once" },
                { "optionId": "reject_once", "kind": "reject_once" }
            ]
        });
        let read_perm = json!({
            "toolCall": { "kind": "read", "title": "Read file" },
            "options": [
                { "optionId": "allow_once", "kind": "allow_once" },
                { "optionId": "reject_once", "kind": "reject_once" }
            ]
        });
        let no_reject_perm = json!({
            "toolCall": { "kind": "execute", "title": "Run shell" },
            "options": [{ "optionId": "allow_once", "kind": "allow_once" }]
        });

        let auto_reply = handle_agent_client_request(
            "session/request_permission",
            Some(&edit_perm),
            &dir,
            &req_id,
            AcpPermissionPolicy::AutoApprove,
        )
        .await;
        assert_eq!(auto_reply["result"]["outcome"]["optionId"], "allow_once");

        let ro_edit_reply = handle_agent_client_request(
            "session/request_permission",
            Some(&edit_perm),
            &dir,
            &req_id,
            AcpPermissionPolicy::ReadOnly,
        )
        .await;
        assert_eq!(ro_edit_reply["result"]["outcome"]["optionId"], "reject_once");

        let ro_read_reply = handle_agent_client_request(
            "session/request_permission",
            Some(&read_perm),
            &dir,
            &req_id,
            AcpPermissionPolicy::ReadOnly,
        )
        .await;
        assert_eq!(ro_read_reply["result"]["outcome"]["optionId"], "allow_once");

        let deny_read_reply = handle_agent_client_request(
            "session/request_permission",
            Some(&read_perm),
            &dir,
            &req_id,
            AcpPermissionPolicy::DenyAll,
        )
        .await;
        assert_eq!(deny_read_reply["result"]["outcome"]["optionId"], "reject_once");

        let deny_cancelled = handle_agent_client_request(
            "session/request_permission",
            Some(&no_reject_perm),
            &dir,
            &req_id,
            AcpPermissionPolicy::DenyAll,
        )
        .await;
        assert_eq!(deny_cancelled["result"]["outcome"]["outcome"], "cancelled");

        // fs/read_text_file: denied under DenyAll, allowed under ReadOnly and AutoApprove.
        let read_params = json!({ "path": target_str });
        let deny_read_file = handle_agent_client_request(
            "fs/read_text_file",
            Some(&read_params),
            &dir,
            &req_id,
            AcpPermissionPolicy::DenyAll,
        )
        .await;
        assert_eq!(deny_read_file["error"]["code"], -32001);

        let ro_read_file = handle_agent_client_request(
            "fs/read_text_file",
            Some(&read_params),
            &dir,
            &req_id,
            AcpPermissionPolicy::ReadOnly,
        )
        .await;
        assert_eq!(ro_read_file["result"]["content"], "hello");

        let auto_read_file = handle_agent_client_request(
            "fs/read_text_file",
            Some(&read_params),
            &dir,
            &req_id,
            AcpPermissionPolicy::AutoApprove,
        )
        .await;
        assert_eq!(auto_read_file["result"]["content"], "hello");

        // Path traversal must stay blocked even under AutoApprove and ReadOnly.
        let escape_params = json!({ "path": "../outside_escape.txt", "content": "nope" });
        for policy in [
            AcpPermissionPolicy::AutoApprove,
            AcpPermissionPolicy::ReadOnly,
            AcpPermissionPolicy::DenyAll,
        ] {
            let r_esc = handle_agent_client_request(
                "fs/read_text_file",
                Some(&escape_params),
                &dir,
                &req_id,
                policy,
            )
            .await;
            assert_eq!(r_esc["error"]["code"], -32001, "read escape allowed for {policy:?}");
            let w_esc = handle_agent_client_request(
                "fs/write_text_file",
                Some(&escape_params),
                &dir,
                &req_id,
                policy,
            )
            .await;
            assert_eq!(w_esc["error"]["code"], -32001, "write escape allowed for {policy:?}");
        }

        // Edge cases on is_read_only_permission_request / select_permission_option.
        assert!(!is_read_only_permission_request(None));
        assert!(!is_read_only_permission_request(Some(&json!({}))));
        assert!(!is_read_only_permission_request(Some(
            &json!({"toolCall": {"kind": ""}})
        )));
        assert!(!is_read_only_permission_request(Some(
            &json!({"toolCall": {"kind": "execute"}})
        )));
        assert!(is_read_only_permission_request(Some(
            &json!({"toolCall": {"kind": "READ"}})
        )));
        assert!(is_read_only_permission_request(Some(
            &json!({"toolCall": {"kind": "Search"}})
        )));
        assert!(!is_read_only_permission_request(Some(
            &json!({"toolCall": {"kind": "FETCH"}})
        )));
        assert!(is_read_only_permission_request(Some(
            &json!({"toolCall": {"kind": "Think"}})
        )));
        assert_eq!(
            select_permission_option(
                Some(&json!({"options": [{"id": "opt_id_allow", "kind": "allow_once"}]})),
                &["allow_once", "allow", "allow_always"]
            ),
            Some("opt_id_allow")
        );
        // `disallow` must never match allow, and `allow_once` must beat `allow_always`.
        assert_eq!(
            select_permission_option(
                Some(&json!({"options": [{"id": "opt_disallow", "kind": "disallow"}]})),
                &["allow_once", "allow", "allow_always"]
            ),
            None
        );
        assert_eq!(
            select_permission_option(
                Some(&json!({"options": [
                    {"id": "opt_always", "kind": "allow_always"},
                    {"id": "opt_once", "kind": "allow_once"}
                ]})),
                &["allow_once", "allow", "allow_always"]
            ),
            Some("opt_once")
        );
        let ro_no_allow_opt = handle_agent_client_request(
            "session/request_permission",
            Some(&json!({
                "toolCall": { "kind": "read" },
                "options": [{ "id": "only_reject", "kind": "reject_once" }]
            })),
            &dir,
            &req_id,
            AcpPermissionPolicy::ReadOnly,
        )
        .await;
        assert_eq!(ro_no_allow_opt["result"]["outcome"]["outcome"], "cancelled");

        let _ = std::fs::remove_dir_all(&dir);

        let mut agent_map = serde_json::Map::new();
        assert_eq!(
            AcpPermissionPolicy::from_agent_spec(&agent_map).unwrap(),
            AcpPermissionPolicy::AutoApprove
        );
        agent_map.insert("config".to_owned(), json!({ "permission_mode": "plan" }));
        assert_eq!(
            AcpPermissionPolicy::from_agent_spec(&agent_map).unwrap(),
            AcpPermissionPolicy::ReadOnly
        );
        agent_map.insert("config".to_owned(), json!({ "permission_mode": "deny_all" }));
        assert_eq!(
            AcpPermissionPolicy::from_agent_spec(&agent_map).unwrap(),
            AcpPermissionPolicy::DenyAll
        );
        agent_map.insert("config".to_owned(), json!({ "permission_mode": "bogus" }));
        assert!(AcpPermissionPolicy::from_agent_spec(&agent_map).is_err());

        agent_map.insert("config".to_owned(), json!({ "sandbox": "read-only" }));
        assert_eq!(
            AcpPermissionPolicy::from_agent_spec(&agent_map).unwrap(),
            AcpPermissionPolicy::ReadOnly
        );
    }

    #[tokio::test]
    async fn acp_permission_mode_enforced_end_to_end_over_stdio_subprocess() {
        let has_python = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_python {
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "starness_acp_perm_e2e_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let readable = dir.join("allowed.txt");
        std::fs::write(&readable, "secret-fixture").expect("write allowed.txt");
        let target_write = dir.join("should_not_exist.txt");
        let agent_py = dir.join("perm_probe.py");
        std::fs::write(
            &agent_py,
            r#"import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def rpc_client(req_id, method, params):
    send({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    while True:
        line = sys.stdin.readline()
        if not line:
            raise RuntimeError("EOF waiting for client response")
        msg = json.loads(line)
        if msg.get("id") == req_id:
            return msg

read_path = sys.argv[1]
write_path = sys.argv[2]

while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    req = json.loads(raw)
    m, rid = req.get("method"), req.get("id")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif m == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "perm-e2e-1"}})
    elif m == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif m == "session/prompt":
        r_read = rpc_client(101, "fs/read_text_file", {"path": read_path})
        r_write = rpc_client(102, "fs/write_text_file", {"path": write_path, "content": "x"})
        r_term = rpc_client(103, "terminal/create", {"command": "echo hi"})
        r_perm_read = rpc_client(104, "session/request_permission", {
            "toolCall": {"kind": "READ"},
            "options": [{"optionId": "allow_r", "kind": "allow_once"}, {"optionId": "deny_r", "kind": "reject_once"}]
        })
        r_perm_edit = rpc_client(105, "session/request_permission", {
            "toolCall": {"kind": "edit"},
            "options": [{"optionId": "allow_e", "kind": "allow_once"}, {"optionId": "deny_e", "kind": "reject_once"}]
        })
        summary = {
            "read": r_read,
            "write": r_write,
            "term": r_term,
            "perm_read": r_perm_read,
            "perm_edit": r_perm_edit,
        }
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": "perm-e2e-1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": json.dumps(summary)}}}
        })
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        break
"#,
        )
        .expect("write perm_probe.py");

        for (mode, expect_read_ok, expect_perm_read) in [
            ("read_only", true, "allow_r"),
            ("deny_all", false, "deny_r"),
        ] {
            let out = execute_acp_turn(
                &ExecCtx::empty(),
                json!({}),
                json!({
                    "agent": {
                        "id": "probe",
                        "protocol": "ACP",
                        "command": "python3",
                        "args": [
                            agent_py.to_string_lossy(),
                            readable.to_string_lossy(),
                            target_write.to_string_lossy(),
                        ],
                        "cwd": dir.to_string_lossy(),
                        "config": { "permission_mode": mode },
                        "timeout_ms": 10000,
                    },
                    "prompt": "probe permissions",
                }),
            )
            .await
            .expect("execute_acp_turn");

            let text = out["text"].as_str().expect("probe text");
            let summary: Value = serde_json::from_str(text).expect("parse probe summary");
            if expect_read_ok {
                assert_eq!(summary["read"]["result"]["content"], "secret-fixture", "{mode}: {summary}");
            } else {
                assert_eq!(summary["read"]["error"]["code"], -32001, "{mode}: {summary}");
            }
            assert_eq!(summary["write"]["error"]["code"], -32001, "{mode}: {summary}");
            assert_eq!(summary["term"]["error"]["code"], -32001, "{mode}: {summary}");
            assert_eq!(
                summary["perm_read"]["result"]["outcome"]["optionId"],
                expect_perm_read,
                "{mode}: {summary}"
            );
            assert_eq!(
                summary["perm_edit"]["result"]["outcome"]["optionId"],
                "deny_e",
                "{mode}: {summary}"
            );
            assert!(!target_write.exists(), "write should never succeed for {mode}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
