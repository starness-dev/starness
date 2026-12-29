use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand, ValueEnum};
use futures::{SinkExt, StreamExt};
use reqwest::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use starlark::syntax::AstModule;
use starness_runtime::HEADLESS_SCHEMA_VERSION;
use starness_runtime::builtins::secrets::{keychain_delete, keychain_get_optional, keychain_set};
use starness_starlark::{chart_dialect, resolve_builtin_module};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};

use crate::HUMAN_TO_STDERR;

pub const DEFAULT_CLOUD_URL: &str = "https://api.starness.cloud";
pub const ENV_CLOUD_TOKEN: &str = "STARNESS_CLOUD_TOKEN";
pub const ENV_CLOUD_URL: &str = "STARNESS_CLOUD_URL";
pub const CLOUD_KEYRING_SERVICE: &str = "starness.cloud";
pub const CLOUD_KEYRING_ACCOUNT: &str = "default";

#[derive(Debug, Subcommand)]
pub enum CloudCommand {
    /// Show authenticated organization, managed credit wallet balance, and workspaces.
    Status(StatusArgs),

    /// Bundle a local `.star` workflow (transitive `load(...)` files and sibling `.ui.json`) and deploy it to Starness Cloud.
    Deploy(DeployArgs),

    /// Start a workflow instance on Starness Cloud (optionally waiting for completion and usage).
    Run(CloudRunArgs),

    /// Dispatch an event to a running cloud workflow instance.
    Send(CloudSendArgs),

    /// Fetch paged JSONL trace logs or stream live SSE trace events for a cloud workflow instance.
    Logs(CloudLogsArgs),

    /// Manage workspace secrets (values are read only from `--from-env` or stdin, never argv).
    Secrets {
        #[command(subcommand)]
        action: CloudSecretsCommand,
    },

    /// Manage workspace webhook and cron triggers.
    Triggers {
        #[command(subcommand)]
        action: CloudTriggersCommand,
    },

    /// Manage custom domains attached to a workspace.
    Domains {
        #[command(subcommand)]
        action: CloudDomainsCommand,
    },

    /// Execute a one-shot command inside a cloud workspace and propagate its exit code.
    Exec(CloudExecArgs),

    /// Open an interactive remote terminal session in a cloud workspace.
    Console(ConsoleArgs),
}

#[derive(Debug, Args)]
pub struct LoginArgs {
    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

    /// Print the verification URL and code without automatically opening the system browser.
    #[arg(long = "no-browser")]
    pub no_browser: bool,

    /// Check whether a Starness Cloud credential is configured without starting device login.
    #[arg(long)]
    pub status: bool,

    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct LogoutArgs {
    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CloudSendArgs {
    /// Deployed workflow machine ID.
    pub machine: String,

    /// Workflow instance ID.
    pub instance_id: String,

    /// Event type name to dispatch (e.g. `APPROVE`, `PROMPT`).
    pub event: String,

    /// Optional JSON object merged into the event payload.
    #[arg(long, value_name = "JSON")]
    pub payload: Option<String>,

    /// Target project ID (`ws_...`) or slug.
    #[arg(long = "project", alias = "workspace", value_name = "PROJECT")]
    pub workspace: Option<String>,

    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

    /// Output format: `human` (default), `json`, or `markdown`.
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CloudSecretKind {
    Workflow,
    Byok,
    #[value(name = "webhook_signing")]
    WebhookSigning,
}

impl CloudSecretKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Workflow => "workflow",
            Self::Byok => "byok",
            Self::WebhookSigning => "webhook_signing",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum CloudSecretsCommand {
    /// List secret names and metadata in a workspace (never values).
    List {
        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Store or update a workspace secret from `--from-env` or stdin (never accepts value in argv).
    Set {
        /// Secret name (e.g. `LINEAR_API_KEY`).
        name: String,

        /// Read the secret value from this environment variable instead of stdin.
        #[arg(long = "from-env", value_name = "ENV_VAR")]
        from_env: Option<String>,

        /// Secret category (`workflow`, `byok`, or `webhook_signing`).
        #[arg(long, value_enum, default_value_t = CloudSecretKind::Workflow)]
        kind: CloudSecretKind,

        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Delete a secret from a workspace.
    Delete {
        /// Secret name to delete.
        name: String,

        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TriggerKindArg {
    Webhook,
    Cron,
}

impl TriggerKindArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Cron => "cron",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum CloudTriggersCommand {
    /// List webhook and cron triggers in a workspace.
    List {
        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Create a webhook or cron trigger in a workspace.
    Create {
        /// Target deployed workflow machine ID.
        #[arg(long, value_name = "MACHINE")]
        machine: String,

        /// Trigger type (`webhook` or `cron`; inferred as `cron` when `--cron` is provided).
        #[arg(long, value_enum)]
        kind: Option<TriggerKindArg>,

        /// Event name to dispatch for webhook triggers.
        #[arg(long, value_name = "EVENT")]
        event: Option<String>,

        /// Optional webhook signature preset (e.g. `stripe`, `github`, `linear`, `slack`).
        #[arg(long, value_name = "PRESET")]
        preset: Option<String>,

        /// Cron expression for scheduled triggers (e.g. `0 9 * * 1-5`).
        #[arg(long, value_name = "EXPR")]
        cron: Option<String>,

        /// IANA timezone for cron triggers (e.g. `UTC`, `America/Los_Angeles`).
        #[arg(long, value_name = "TZ")]
        timezone: Option<String>,

        /// Optional initial context JSON object for triggered runs.
        #[arg(long, value_name = "JSON")]
        context: Option<String>,

        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Delete a trigger from a workspace.
    Delete {
        /// Trigger ID to delete.
        trigger_id: String,

        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CloudDomainsCommand {
    /// List custom domains attached to a workspace.
    List {
        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Attach a custom domain hostname to a workspace (optionally pinned to a single machine).
    Add {
        /// Custom domain hostname (e.g. `workflows.example.com`).
        hostname: String,

        /// Optional workflow machine ID to pin this domain to.
        #[arg(long, value_name = "MACHINE")]
        machine: Option<String>,

        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Trigger or check DNS and TLS verification for a custom domain.
    Verify {
        /// Custom domain hostname to verify.
        hostname: String,

        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Remove a custom domain from a workspace.
    Delete {
        /// Custom domain hostname to remove.
        hostname: String,

        /// Target workspace ID (`ws_...`) or slug.
        #[arg(long, value_name = "WORKSPACE")]
        workspace: Option<String>,

        /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
        #[arg(long = "cloud-url", value_name = "URL")]
        cloud_url: Option<String>,

        /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct CloudExecArgs {
    /// Target workspace ID (`ws_...`) or slug.
    #[arg(long, value_name = "WORKSPACE")]
    pub workspace: Option<String>,

    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,

    /// Command and arguments to execute inside the workspace.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub cmd: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ConsoleArgs {
    /// Target workspace ID (`ws_...`) or slug.
    #[arg(long, value_name = "WORKSPACE")]
    pub workspace: Option<String>,

    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DeployArgs {
    /// Entry `.star` statechart file to bundle and deploy.
    pub file: PathBuf,

    /// Target project ID (`ws_...`) or slug (created automatically if it does not exist).
    /// When omitted, derived from `starness.toml` or the `.star` filename.
    #[arg(long = "project", alias = "workspace", value_name = "PROJECT")]
    pub project: Option<String>,

    /// Deprecated alias for `--project` (kept hidden for backwards compatibility).
    #[arg(long = "create-workspace", value_name = "SLUG", hide = true)]
    pub create_workspace: Option<String>,

    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CloudRunArgs {
    /// Deployed statechart ID.
    pub machine: String,

    /// Target project ID (`ws_...`) or slug.
    #[arg(long = "project", alias = "workspace", value_name = "PROJECT")]
    pub workspace: Option<String>,

    /// JSON object passed as statechart `input` (mutually exclusive with `--context`).
    #[arg(long, value_name = "JSON")]
    pub input: Option<String>,

    /// JSON object merged into initial statechart `context` (mutually exclusive with `--input`).
    #[arg(long, value_name = "JSON")]
    pub context: Option<String>,

    /// Explicit instance ID to assign (used with `--idempotent` for safe retries).
    #[arg(long, value_name = "ID")]
    pub id: Option<String>,

    /// Return the existing instance if `--id` already exists instead of failing with conflict.
    #[arg(long)]
    pub idempotent: bool,

    /// Return immediately after creating the instance (prints `instance_id` and `instance_url`).
    #[arg(long, alias = "no-wait")]
    pub detach: bool,

    /// Statechart boundary predicate to wait for: `waiting` (default, stops at waiting or terminal),
    /// `final` (wait until terminal), or a specific state ID.
    #[arg(long, default_value = "waiting", value_name = "BOUNDARY")]
    pub until: String,

    /// With `--json`, stream line-delimited JSON (NDJSON) milestones as they occur.
    #[arg(long)]
    pub stream: bool,

    /// Compatibility flag (waiting for the first quiescent boundary is now the default).
    #[arg(long, hide = true)]
    pub wait: bool,

    /// Safety ceiling in milliseconds while waiting for the `--until` boundary.
    #[arg(long = "timeout-ms", value_name = "MS")]
    pub timeout_ms: Option<u64>,

    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

    /// Output format: `human` (default), `json`, or `markdown`.
    #[arg(long, value_name = "FORMAT")]
    pub format: Option<String>,

    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CloudLogsArgs {
    /// Deployed workflow machine ID.
    pub machine: String,

    /// Workflow instance ID.
    pub instance_id: String,

    /// Target project ID (`ws_...`) or slug.
    #[arg(long = "project", alias = "workspace", value_name = "PROJECT")]
    pub workspace: Option<String>,

    /// Return trace records strictly after this sequence number.
    #[arg(long, default_value_t = 0)]
    pub after: u64,

    /// Maximum number of trace records to return in paged mode (`0` for unlimited).
    #[arg(long, default_value_t = 100)]
    pub limit: usize,

    /// Stream live trace events over Server-Sent Events until completion or `SIGINT`.
    #[arg(short = 'f', long)]
    pub follow: bool,

    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

    /// Emit machine-readable JSON (`schema_version: 1`) on stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone)]
struct CloudConfig {
    base_url: String,
    token: SecretString,
}

impl fmt::Debug for CloudConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudConfig")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenSource {
    Env,
    Keyring,
}

impl TokenSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Keyring => "keyring",
        }
    }
}

/// Persistence boundary for Starness Cloud bearer tokens.
///
/// Storing credentials behind a `TokenStore` trait keeps `SecretString` values inside the OS
/// keyring (`starness.cloud`) in production while allowing tests to inject an in-memory stub
/// without touching the developer's real keychain.
trait TokenStore: Send + Sync {
    fn get(&self) -> Result<Option<SecretString>, CloudError>;
    fn set(&self, token: &SecretString) -> Result<(), CloudError>;
    fn delete(&self) -> Result<bool, CloudError>;
}

struct OsKeyringTokenStore;

impl TokenStore for OsKeyringTokenStore {
    fn get(&self) -> Result<Option<SecretString>, CloudError> {
        keychain_get_optional(CLOUD_KEYRING_SERVICE, CLOUD_KEYRING_ACCOUNT).map_err(|e| {
            CloudError::Transport {
                message: format!("failed reading Starness Cloud token from OS keyring: {e}"),
            }
        })
    }

    fn set(&self, token: &SecretString) -> Result<(), CloudError> {
        keychain_set(CLOUD_KEYRING_SERVICE, CLOUD_KEYRING_ACCOUNT, token).map_err(|e| {
            CloudError::Transport {
                message: format!("failed storing Starness Cloud token in OS keyring: {e}"),
            }
        })
    }

    fn delete(&self) -> Result<bool, CloudError> {
        keychain_delete(CLOUD_KEYRING_SERVICE, CLOUD_KEYRING_ACCOUNT).map_err(|e| {
            CloudError::Transport {
                message: format!("failed deleting Starness Cloud token from OS keyring: {e}"),
            }
        })
    }
}

#[derive(Debug)]
enum CloudError {
    AuthRequired {
        message: String,
    },
    InvalidInput {
        code: &'static str,
        message: String,
    },
    Bundle {
        code: &'static str,
        message: String,
    },
    MissingSecrets {
        message: String,
        missing: Vec<String>,
        secrets_url: Option<String>,
    },
    Api {
        status: u16,
        code: String,
        message: String,
    },
    Transport {
        message: String,
    },
    Interrupted,
}

impl CloudError {
    fn code(&self) -> &str {
        match self {
            Self::AuthRequired { .. } => "auth_required",
            Self::InvalidInput { code, .. } => code,
            Self::Bundle { code, .. } => code,
            Self::MissingSecrets { .. } => "missing_secrets",
            Self::Api { code, .. } => code.as_str(),
            Self::Transport { .. } => "transport_error",
            Self::Interrupted => "interrupted",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::AuthRequired { message }
            | Self::InvalidInput { message, .. }
            | Self::Bundle { message, .. }
            | Self::MissingSecrets { message, .. }
            | Self::Api { message, .. }
            | Self::Transport { message } => message.clone(),
            Self::Interrupted => "interrupted by SIGINT".to_owned(),
        }
    }

    fn exit_code(&self) -> ExitCode {
        match self {
            Self::Interrupted => ExitCode::from(130),
            _ => ExitCode::from(1),
        }
    }

    fn status(&self) -> Option<u16> {
        match self {
            Self::MissingSecrets { .. } => Some(422),
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StarBundle {
    entry_file: String,
    files: BTreeMap<String, String>,
}

pub fn run_cloud(action: CloudCommand) -> ExitCode {
    match action {
        CloudCommand::Status(args) => run_with_runtime(args.json, exec_status(args)),
        CloudCommand::Deploy(args) => run_deploy(args),
        CloudCommand::Run(args) => {
            let json_mode = args.json
                || args
                    .format
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case("json"));
            run_with_runtime(json_mode, exec_run(args))
        }
        CloudCommand::Send(args) => {
            let json_mode = args.json
                || args
                    .format
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case("json"));
            run_with_runtime(json_mode, exec_send(args))
        }
        CloudCommand::Logs(args) => run_with_runtime(args.json, exec_logs(args)),
        CloudCommand::Secrets { action } => {
            let json_mode = match &action {
                CloudSecretsCommand::List { json, .. }
                | CloudSecretsCommand::Set { json, .. }
                | CloudSecretsCommand::Delete { json, .. } => *json,
            };
            run_with_runtime(json_mode, exec_secrets(action))
        }
        CloudCommand::Triggers { action } => {
            let json_mode = match &action {
                CloudTriggersCommand::List { json, .. }
                | CloudTriggersCommand::Create { json, .. }
                | CloudTriggersCommand::Delete { json, .. } => *json,
            };
            run_with_runtime(json_mode, exec_triggers(action))
        }
        CloudCommand::Domains { action } => {
            let json_mode = match &action {
                CloudDomainsCommand::List { json, .. }
                | CloudDomainsCommand::Add { json, .. }
                | CloudDomainsCommand::Verify { json, .. }
                | CloudDomainsCommand::Delete { json, .. } => *json,
            };
            run_with_runtime(json_mode, exec_domains(action))
        }
        CloudCommand::Exec(args) => run_with_exit_code(args.json, exec_workspace_cmd(args)),
        CloudCommand::Console(args) => run_console(args),
    }
}

pub fn run_login(args: LoginArgs) -> ExitCode {
    run_with_runtime(args.json, exec_login(args))
}

pub fn run_logout(args: LogoutArgs) -> ExitCode {
    run_with_runtime(args.json, exec_logout(args))
}

pub fn run_deploy(args: DeployArgs) -> ExitCode {
    run_with_runtime(args.json, exec_deploy(args))
}

pub fn run_console(args: ConsoleArgs) -> ExitCode {
    run_with_runtime(false, exec_console(args))
}

fn run_with_runtime<F>(json_mode: bool, fut: F) -> ExitCode
where
    F: std::future::Future<Output = Result<(), CloudError>>,
{
    run_with_exit_code(json_mode, async move {
        fut.await?;
        Ok(ExitCode::SUCCESS)
    })
}

fn run_with_exit_code<F>(json_mode: bool, fut: F) -> ExitCode
where
    F: std::future::Future<Output = Result<ExitCode, CloudError>>,
{
    if json_mode {
        HUMAN_TO_STDERR.store(true, Ordering::Relaxed);
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let err = CloudError::Transport {
                message: format!("failed to build async runtime: {e}"),
            };
            emit_error(&err, json_mode);
            return err.exit_code();
        }
    };
    match rt.block_on(fut) {
        Ok(code) => code,
        Err(err) => {
            emit_error(&err, json_mode);
            err.exit_code()
        }
    }
}

fn missing_secrets_next_steps(missing: &[String], secrets_url: Option<&str>) -> Vec<String> {
    let mut steps = Vec::new();
    if let Some(url) = secrets_url {
        steps.push(format!(
            "Open {url} in your browser to add the missing workspace secret(s) without exposing values to the terminal."
        ));
    }
    if let Some(first) = missing.first() {
        steps.push(format!(
            "Or set via CLI from an environment variable: starness cloud secrets set {first} --from-env {first}"
        ));
    } else {
        steps.push(
            "Or set via CLI from an environment variable: starness cloud secrets set <NAME> --from-env <ENV_VAR>"
                .to_owned(),
        );
    }
    steps.push("Re-run `starness cloud deploy <file.star>` once all required secrets are stored.".to_owned());
    steps
}

fn emit_error(err: &CloudError, json_mode: bool) {
    if json_mode {
        let mut obj = Map::new();
        obj.insert("schema_version".to_owned(), json!(HEADLESS_SCHEMA_VERSION));
        obj.insert("ok".to_owned(), json!(false));
        obj.insert("error".to_owned(), json!(err.code()));
        obj.insert("message".to_owned(), json!(err.message()));
        if let Some(status) = err.status() {
            obj.insert("status".to_owned(), json!(status));
        }
        if let CloudError::MissingSecrets {
            missing,
            secrets_url,
            ..
        } = err
        {
            obj.insert("missing".to_owned(), json!(missing));
            if let Some(url) = secrets_url {
                obj.insert("secrets_url".to_owned(), json!(url));
            }
            obj.insert(
                "next_steps".to_owned(),
                json!(missing_secrets_next_steps(missing, secrets_url.as_deref())),
            );
        }
        println!("{}", Value::Object(obj));
    } else if let CloudError::MissingSecrets {
        message,
        missing,
        secrets_url,
    } = err
    {
        eprintln!("ERROR [missing_secrets]: {message}");
        if !missing.is_empty() {
            eprintln!("Missing required secret(s): {}", missing.join(", "));
        }
        for step in missing_secrets_next_steps(missing, secrets_url.as_deref()) {
            eprintln!("  -> {step}");
        }
    } else {
        eprintln!("ERROR [{}]: {}", err.code(), err.message());
    }
}

fn resolve_cloud_base_url(cloud_url_flag: Option<&str>) -> String {
    cloud_url_flag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var(ENV_CLOUD_URL)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_CLOUD_URL.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn resolve_cloud_config(
    cloud_url_flag: Option<&str>,
    json_mode: bool,
) -> Result<CloudConfig, CloudError> {
    let store = OsKeyringTokenStore;
    resolve_cloud_config_with_store(cloud_url_flag, json_mode, &store).map(|(cfg, _)| cfg)
}

fn resolve_cloud_config_with_store(
    cloud_url_flag: Option<&str>,
    json_mode: bool,
    store: &dyn TokenStore,
) -> Result<(CloudConfig, TokenSource), CloudError> {
    let base_url = resolve_cloud_base_url(cloud_url_flag);

    // Priority order: explicit `STARNESS_CLOUD_TOKEN` env var overrides the OS keyring so CI
    // jobs and automation tokens take precedence over an interactive developer login.
    if let Some(env_token) = std::env::var(ENV_CLOUD_TOKEN)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return Ok((
            CloudConfig {
                base_url,
                token: SecretString::from(env_token),
            },
            TokenSource::Env,
        ));
    }

    if let Some(keyring_token) = store.get()? {
        return Ok((
            CloudConfig {
                base_url,
                token: keyring_token,
            },
            TokenSource::Keyring,
        ));
    }

    let non_tty = json_mode || !std::io::stdin().is_terminal();
    let message = if non_tty {
        format!(
            "authentication required in non-interactive mode: set `{ENV_CLOUD_TOKEN}` (`st_pat_...`) or run `starness login` interactively"
        )
    } else {
        format!(
            "not authenticated: run `starness login` or export `{ENV_CLOUD_TOKEN}=st_pat_...` and retry"
        )
    };
    Err(CloudError::AuthRequired { message })
}

fn build_http_client(timeout: Option<Duration>) -> Result<reqwest::Client, CloudError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("starness-cli/", env!("CARGO_PKG_VERSION")));
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder.build().map_err(|e| CloudError::Transport {
        message: format!("failed to initialize HTTP client: {e}"),
    })
}

fn validate_path_segment(label: &str, raw: &str) -> Result<String, CloudError> {
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed != "."
        && trimmed != ".."
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(CloudError::InvalidInput {
            code: "invalid_identifier",
            message: format!(
                "{label} `{raw}` must be 1..=128 ASCII [A-Za-z0-9._-] characters and not `.` or `..`"
            ),
        });
    }
    Ok(trimmed.to_owned())
}

async fn parse_api_error(resp: reqwest::Response) -> CloudError {
    let status = resp.status();
    let status_u16 = status.as_u16();
    let body_text = resp.text().await.unwrap_or_default();
    if let Ok(parsed) = serde_json::from_str::<Value>(&body_text) {
        let code = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or(if status == StatusCode::UNAUTHORIZED {
                "auth_required"
            } else {
                "api_error"
            })
            .to_owned();
        let message = parsed
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("HTTP {status_u16}: {body_text}"));
        if status == StatusCode::UNPROCESSABLE_ENTITY && code == "missing_secrets" {
            let missing = parsed
                .get("missing")
                .or_else(|| parsed.get("missing_secrets"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let secrets_url = parsed
                .get("secrets_url")
                .and_then(Value::as_str)
                .map(str::to_owned);
            return CloudError::MissingSecrets {
                message,
                missing,
                secrets_url,
            };
        }
        return CloudError::Api {
            status: status_u16,
            code,
            message,
        };
    }
    let code = if status == StatusCode::UNAUTHORIZED {
        "auth_required"
    } else {
        "api_error"
    };
    let message = if body_text.trim().is_empty() {
        format!("request failed with HTTP {status_u16}")
    } else {
        format!("HTTP {status_u16}: {}", body_text.trim())
    };
    CloudError::Api {
        status: status_u16,
        code: code.to_owned(),
        message,
    }
}

async fn send_json_request(
    req: reqwest::RequestBuilder,
) -> Result<Value, CloudError> {
    let resp = tokio::select! {
        res = req.send() => res.map_err(|e| CloudError::Transport {
            message: format!("HTTP request failed: {e}"),
        })?,
        _ = tokio::signal::ctrl_c() => return Err(CloudError::Interrupted),
    };
    if !resp.status().is_success() {
        return Err(parse_api_error(resp).await);
    }
    resp.json::<Value>().await.map_err(|e| CloudError::Transport {
        message: format!("invalid JSON response from Control Plane: {e}"),
    })
}

async fn fetch_workspaces(
    client: &reqwest::Client,
    cfg: &CloudConfig,
    slug_filter: Option<&str>,
) -> Result<Vec<Value>, CloudError> {
    let mut url = format!("{}/v1/projects", cfg.base_url);
    if let Some(slug) = slug_filter {
        let safe_slug = validate_path_segment("project slug", slug)?;
        url.push_str(&format!("?slug={safe_slug}"));
    }
    let payload = send_json_request(
        client
            .get(&url)
            .bearer_auth(cfg.token.expose_secret()),
    )
    .await?;
    Ok(payload
        .get("projects")
        .or_else(|| payload.get("workspaces"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

async fn create_workspace(
    client: &reqwest::Client,
    cfg: &CloudConfig,
    slug: &str,
) -> Result<String, CloudError> {
    let safe_slug = validate_path_segment("project slug", slug)?;
    let url = format!("{}/v1/projects", cfg.base_url);
    let created = send_json_request(
        client
            .post(&url)
            .bearer_auth(cfg.token.expose_secret())
            .json(&json!({
                "slug": safe_slug,
                "disk_mode": "durable",
            })),
    )
    .await?;
    created
        .get("project_id")
        .or_else(|| created.get("workspace_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| CloudError::Transport {
            message: "Control Plane create-project response missing `project_id`".to_owned(),
        })
}

fn sanitize_project_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let truncated: String = trimmed.chars().take(40).collect();
    let clean = truncated.trim_end_matches('-');
    if clean.is_empty() {
        "default".to_owned()
    } else {
        clean.to_owned()
    }
}

fn read_starness_toml_project_name(dir: &Path) -> Option<String> {
    let toml_path = dir.join("starness.toml");
    let content = std::fs::read_to_string(toml_path).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=')
            && matches!(key.trim(), "name" | "project")
        {
            let unquoted = val
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim();
            if !unquoted.is_empty() {
                return Some(sanitize_project_slug(unquoted));
            }
        }
    }
    None
}

fn derive_project_slug(entry_file: &Path) -> String {
    if let Some(parent) = entry_file.parent()
        && let Some(name) = read_starness_toml_project_name(parent)
    {
        return name;
    }
    let stem = entry_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("default");
    sanitize_project_slug(stem)
}

async fn upsert_project_id(
    client: &reqwest::Client,
    cfg: &CloudConfig,
    explicit_project: Option<&str>,
    entry_file: &Path,
) -> Result<(String, String), CloudError> {
    if let Some(raw) = explicit_project {
        let trimmed = raw.trim();
        if trimmed.starts_with("ws_") {
            let id = validate_path_segment("project_id", trimmed)?;
            return Ok((id.clone(), id));
        }
        let slug = sanitize_project_slug(trimmed);
        let existing = fetch_workspaces(client, cfg, Some(&slug)).await?;
        if let Some(id) = existing
            .first()
            .and_then(|w| w.get("project_id").or_else(|| w.get("workspace_id")))
            .and_then(Value::as_str)
        {
            return Ok((id.to_owned(), slug));
        }
        let id = create_workspace(client, cfg, &slug).await?;
        return Ok((id, slug));
    }

    let derived = derive_project_slug(entry_file);
    let existing = fetch_workspaces(client, cfg, Some(&derived)).await?;
    if let Some(id) = existing
        .first()
        .and_then(|w| w.get("project_id").or_else(|| w.get("workspace_id")))
        .and_then(Value::as_str)
    {
        return Ok((id.to_owned(), derived));
    }
    let id = create_workspace(client, cfg, &derived).await?;
    Ok((id, derived))
}

async fn resolve_workspace_id(
    client: &reqwest::Client,
    cfg: &CloudConfig,
    workspace_flag: Option<&str>,
    create_workspace_flag: Option<&str>,
    auto_create_default: bool,
) -> Result<String, CloudError> {
    if workspace_flag.is_some() && create_workspace_flag.is_some() {
        return Err(CloudError::InvalidInput {
            code: "conflicting_arguments",
            message: "cannot pass both `--workspace` and `--create-workspace`".to_owned(),
        });
    }

    if let Some(slug) = create_workspace_flag {
        let existing = fetch_workspaces(client, cfg, Some(slug)).await?;
        if let Some(ws_id) = existing
            .first()
            .and_then(|w| w.get("workspace_id"))
            .and_then(Value::as_str)
        {
            return Ok(ws_id.to_owned());
        }
        return create_workspace(client, cfg, slug).await;
    }

    if let Some(raw_ws) = workspace_flag {
        let trimmed = raw_ws.trim();
        // Control Plane workspace IDs always carry the `ws_` prefix; use them directly
        // to avoid an extra lookup round-trip before deploy/run/logs.
        if trimmed.starts_with("ws_") {
            return validate_path_segment("workspace_id", trimmed);
        }
        let matches = fetch_workspaces(client, cfg, Some(trimmed)).await?;
        if let Some(ws_id) = matches
            .first()
            .and_then(|w| w.get("workspace_id"))
            .and_then(Value::as_str)
        {
            return Ok(ws_id.to_owned());
        }
        return Err(CloudError::Api {
            status: 404,
            code: "workspace_not_found".to_owned(),
            message: format!(
                "workspace `{trimmed}` not found (pass `--create-workspace {trimmed}` to create it)"
            ),
        });
    }

    let list = fetch_workspaces(client, cfg, None).await?;
    if let Some(default_ws) = list
        .iter()
        .find(|w| w.get("slug").and_then(Value::as_str) == Some("default"))
        .and_then(|w| w.get("workspace_id"))
        .and_then(Value::as_str)
    {
        return Ok(default_ws.to_owned());
    }
    if list.len() == 1
        && let Some(only_id) = list[0].get("workspace_id").and_then(Value::as_str)
    {
        return Ok(only_id.to_owned());
    }
    if list.is_empty() {
        if auto_create_default {
            return create_workspace(client, cfg, "default").await;
        }
        return Err(CloudError::Api {
            status: 404,
            code: "workspace_not_found".to_owned(),
            message: "no workspaces found in organization; deploy with `--create-workspace <slug>` first"
                .to_owned(),
        });
    }
    Err(CloudError::InvalidInput {
        code: "ambiguous_workspace",
        message: "multiple workspaces exist and none is named `default`; pass `--workspace <id_or_slug>`"
            .to_owned(),
    })
}

fn ensure_headless_envelope(mut val: Value) -> Value {
    if let Some(obj) = val.as_object_mut() {
        obj.entry("schema_version".to_owned())
            .or_insert_with(|| json!(HEADLESS_SCHEMA_VERSION));
        obj.entry("ok".to_owned()).or_insert_with(|| json!(true));
        val
    } else {
        json!({
            "schema_version": HEADLESS_SCHEMA_VERSION,
            "ok": true,
            "data": val,
        })
    }
}

fn print_json_stdout(val: &Value) -> Result<(), CloudError> {
    let text = serde_json::to_string_pretty(val).map_err(|e| CloudError::Transport {
        message: format!("failed to serialize JSON output: {e}"),
    })?;
    println!("{text}");
    Ok(())
}

async fn exec_status(args: StatusArgs) -> Result<(), CloudError> {
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), args.json)?;
    let client = build_http_client(Some(Duration::from_secs(30)))?;
    let url = format!("{}/v1/status", cfg.base_url);
    let payload = send_json_request(
        client
            .get(&url)
            .bearer_auth(cfg.token.expose_secret()),
    )
    .await?;
    let enveloped = ensure_headless_envelope(payload);

    if args.json {
        return print_json_stdout(&enveloped);
    }

    let org_slug = enveloped
        .pointer("/org/slug")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let plan = enveloped
        .pointer("/org/plan_tier")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let avail_usd = enveloped
        .pointer("/wallet/available_usd")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let held_usd = enveloped
        .pointer("/wallet/held_usd")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    println!("Org    : {org_slug} ({plan})");
    println!("Wallet : ${avail_usd:.4} available (${held_usd:.4} held)");
    let workspaces = enveloped
        .get("workspaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if workspaces.is_empty() {
        println!("Workspaces: (none)");
    } else {
        println!("Workspaces:");
        for ws in &workspaces {
            let id = ws.get("workspace_id").and_then(Value::as_str).unwrap_or("-");
            let slug = ws.get("slug").and_then(Value::as_str).unwrap_or("-");
            let status = ws.get("status").and_then(Value::as_str).unwrap_or("-");
            println!("  {id}  {slug:<20}  {status}");
        }
    }
    Ok(())
}

fn relative_bundle_key(root: &Path, canon_file: &Path) -> Result<String, CloudError> {
    let rel = canon_file.strip_prefix(root).map_err(|_| CloudError::Bundle {
        code: "path_traversal",
        message: format!(
            "bundled file `{}` escapes entry directory `{}`",
            canon_file.display(),
            root.display()
        ),
    })?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| CloudError::Bundle {
                    code: "invalid_bundle_path",
                    message: format!("non-UTF-8 path component in `{}`", rel.display()),
                })?;
                parts.push(s);
            }
            _ => {
                return Err(CloudError::Bundle {
                    code: "path_traversal",
                    message: format!("invalid bundle path `{}`", rel.display()),
                });
            }
        }
    }
    if parts.is_empty() {
        return Err(CloudError::Bundle {
            code: "invalid_bundle_path",
            message: "empty bundle file path".to_owned(),
        });
    }
    Ok(parts.join("/"))
}

fn validate_local_load_target(module_id: &str) -> Result<(), CloudError> {
    if module_id.is_empty()
        || module_id.starts_with('/')
        || module_id.starts_with('\\')
        || Path::new(module_id).is_absolute()
    {
        return Err(CloudError::Bundle {
            code: "invalid_load_path",
            message: format!("load `{module_id}` must be a relative path inside the bundle root"),
        });
    }
    if module_id.contains('\\') {
        return Err(CloudError::Bundle {
            code: "invalid_load_path",
            message: format!("load `{module_id}` must use forward slashes"),
        });
    }
    Ok(())
}

fn package_star_bundle(entry_path: &Path) -> Result<StarBundle, CloudError> {
    if !entry_path.exists() {
        return Err(CloudError::Bundle {
            code: "missing_entry_file",
            message: format!("entry file `{}` does not exist", entry_path.display()),
        });
    }
    if !entry_path.is_file() {
        return Err(CloudError::Bundle {
            code: "invalid_entry_file",
            message: format!("entry path `{}` is not a regular file", entry_path.display()),
        });
    }
    if entry_path.extension().and_then(|e| e.to_str()) != Some("star") {
        return Err(CloudError::Bundle {
            code: "invalid_entry_file",
            message: format!("entry file `{}` must have a `.star` extension", entry_path.display()),
        });
    }

    let canon_entry = fs::canonicalize(entry_path).map_err(|e| CloudError::Bundle {
        code: "io_error",
        message: format!("failed to resolve `{}`: {e}", entry_path.display()),
    })?;
    let canon_root = canon_entry
        .parent()
        .ok_or_else(|| CloudError::Bundle {
            code: "invalid_entry_file",
            message: format!("entry file `{}` has no parent directory", entry_path.display()),
        })?
        .to_path_buf();

    let entry_file = relative_bundle_key(&canon_root, &canon_entry)?;
    let dialect = chart_dialect();

    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(canon_entry);

    while let Some(current_path) = queue.pop_front() {
        if !visited.insert(current_path.clone()) {
            continue;
        }
        let rel_key = relative_bundle_key(&canon_root, &current_path)?;
        let source = fs::read_to_string(&current_path).map_err(|e| CloudError::Bundle {
            code: "io_error",
            message: format!("failed to read `{rel_key}`: {e}"),
        })?;
        files.insert(rel_key.clone(), source.clone());

        if let Some(stem) = current_path.file_stem().and_then(|s| s.to_str())
            && let Some(parent) = current_path.parent()
        {
            let ui_candidate = parent.join(format!("{stem}.ui.json"));
            if ui_candidate.is_file() {
                let canon_ui = fs::canonicalize(&ui_candidate).map_err(|e| CloudError::Bundle {
                    code: "io_error",
                    message: format!("failed to resolve sibling UI file: {e}"),
                })?;
                let ui_key = relative_bundle_key(&canon_root, &canon_ui)?;
                let ui_text = fs::read_to_string(&canon_ui).map_err(|e| CloudError::Bundle {
                    code: "io_error",
                    message: format!("failed to read `{ui_key}`: {e}"),
                })?;
                files.insert(ui_key, ui_text);
            }
        }

        // Parse via Starlark's AST rather than regex scanning so multiline `load(...)`
        // statements are discovered accurately and string literals cannot produce false loads.
        let ast = AstModule::parse(&rel_key, source, &dialect).map_err(|e| CloudError::Bundle {
            code: "parse_error",
            message: format!("failed to parse `{rel_key}`: {e}"),
        })?;

        let current_dir = current_path.parent().unwrap_or(&canon_root);
        for load in ast.loads() {
            let module_id = load.module_id;
            if module_id.starts_with("@starness/") || resolve_builtin_module(module_id).is_some() {
                continue;
            }
            validate_local_load_target(module_id)?;

            let candidate = current_dir.join(module_id);
            if !candidate.exists() {
                let mut depth = 0_i32;
                let mut escapes = false;
                for comp in Path::new(module_id).components() {
                    match comp {
                        Component::ParentDir => {
                            depth -= 1;
                            if depth < 0 {
                                escapes = true;
                            }
                        }
                        Component::Normal(_) => depth += 1,
                        _ => {}
                    }
                }
                if escapes {
                    return Err(CloudError::Bundle {
                        code: "path_traversal",
                        message: format!(
                            "load `{module_id}` in `{rel_key}` escapes bundle root `{}`",
                            canon_root.display()
                        ),
                    });
                }
                return Err(CloudError::Bundle {
                    code: "missing_dependency",
                    message: format!("load `{module_id}` in `{rel_key}` not found"),
                });
            }

            // Canonicalize before checking `starts_with(&canon_root)` so symlinks and
            // nested `..` segments that escape the entry directory are rejected locally
            // before any network request is made.
            let canon_dep = fs::canonicalize(&candidate).map_err(|e| CloudError::Bundle {
                code: "io_error",
                message: format!("failed to resolve load `{module_id}` in `{rel_key}`: {e}"),
            })?;
            if !canon_dep.starts_with(&canon_root) {
                return Err(CloudError::Bundle {
                    code: "path_traversal",
                    message: format!(
                        "load `{module_id}` in `{rel_key}` escapes bundle root `{}`",
                        canon_root.display()
                    ),
                });
            }
            if !visited.contains(&canon_dep) {
                queue.push_back(canon_dep);
            }
        }
    }

    Ok(StarBundle { entry_file, files })
}

async fn exec_deploy(args: DeployArgs) -> Result<(), CloudError> {
    if args.project.is_some() && args.create_workspace.is_some() {
        return Err(CloudError::InvalidInput {
            code: "conflicting_arguments",
            message: "cannot pass both `--project` and `--create-workspace`".to_owned(),
        });
    }
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), args.json)?;
    let bundle = package_star_bundle(&args.file)?;
    let client = build_http_client(Some(Duration::from_secs(120)))?;
    let explicit_project = args
        .project
        .as_deref()
        .or(args.create_workspace.as_deref());
    let (project_id, project_slug) =
        upsert_project_id(&client, &cfg, explicit_project, &args.file).await?;

    let url = format!("{}/v1/projects/{project_id}/deployments", cfg.base_url);
    let body = json!({
        "entry_file": bundle.entry_file,
        "files": bundle.files,
        "capabilities": {},
    });
    let payload = send_json_request(
        client
            .post(&url)
            .bearer_auth(cfg.token.expose_secret())
            .json(&body),
    )
    .await?;
    let mut enveloped = ensure_headless_envelope(payload);
    if let Some(obj) = enveloped.as_object_mut() {
        let bundled_paths: Vec<String> = bundle.files.keys().cloned().collect();
        obj.entry("bundled_files".to_owned())
            .or_insert_with(|| json!(bundled_paths));
    }

    if args.json {
        return print_json_stdout(&enveloped);
    }

    let dep_id = enveloped
        .get("deployment_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let version = enveloped
        .get("version")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let reloaded = enveloped
        .get("reloaded_in_place")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let statecharts: Vec<&str> = enveloped
        .get("statecharts")
        .or_else(|| enveloped.get("machines"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    println!(
        "Deployed {} ({} file{}) -> project {} ({}) deployment {} v{} (reloaded_in_place={})",
        bundle.entry_file,
        bundle.files.len(),
        if bundle.files.len() == 1 { "" } else { "s" },
        project_slug,
        project_id,
        dep_id,
        version,
        reloaded
    );
    if !statecharts.is_empty() {
        println!("Statecharts: {}", statecharts.join(", "));
    }
    if let Some(public_url) = enveloped
        .get("urls")
        .and_then(|u| u.get("public_url"))
        .and_then(Value::as_str)
    {
        println!("URL        : {public_url}");
    }
    if let Some(sc_urls) = enveloped
        .get("urls")
        .and_then(|u| u.get("statecharts").or_else(|| u.get("workflow_subdomains")))
        .and_then(Value::as_object)
    {
        for (name, url_val) in sc_urls {
            if let Some(u) = url_val.as_str() {
                println!("  {name}: {u}");
            }
        }
    }
    Ok(())
}

fn parse_json_object_arg(flag: &str, raw: &str) -> Result<Value, CloudError> {
    let val: Value = serde_json::from_str(raw).map_err(|e| CloudError::InvalidInput {
        code: "invalid_json",
        message: format!("invalid JSON for `{flag}`: {e}"),
    })?;
    if !val.is_object() {
        return Err(CloudError::InvalidInput {
            code: "invalid_json",
            message: format!("`{flag}` must be a JSON object"),
        });
    }
    Ok(val)
}

fn snapshot_matches_until(snap: &Value, until: &str) -> bool {
    let status = snap.get("status").and_then(Value::as_str).unwrap_or("");
    let is_terminal = matches!(status, "completed" | "failed" | "cancelled" | "canceled")
        || snap.get("done").and_then(Value::as_bool) == Some(true);
    match until.trim().to_ascii_lowercase().as_str() {
        "" | "waiting" | "quiescent" => is_terminal || status == "waiting",
        "final" | "done" | "completed" => is_terminal,
        target_state => {
            if is_terminal {
                return true;
            }
            snap.get("active_states")
                .or_else(|| snap.get("states"))
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().filter_map(Value::as_str).any(|s| {
                        s.eq_ignore_ascii_case(target_state)
                            || s.rsplit('.').next().is_some_and(|leaf| leaf.eq_ignore_ascii_case(target_state))
                    })
                })
        }
    }
}

fn resolve_cloud_output_mode(
    json_flag: bool,
    format_flag: Option<&str>,
) -> Result<(bool, bool), CloudError> {
    match (
        json_flag,
        format_flag.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
    ) {
        (true, None | Some("json")) => Ok((true, false)),
        (true, Some(other)) => Err(CloudError::InvalidInput {
            code: "conflicting_arguments",
            message: format!("cannot combine `--json` with `--format {other}`"),
        }),
        (false, None | Some("human")) => Ok((false, false)),
        (false, Some("json")) => Ok((true, false)),
        (false, Some("markdown" | "md")) => Ok((false, true)),
        (false, Some(other)) => Err(CloudError::InvalidInput {
            code: "invalid_format",
            message: format!(
                "unsupported `--format` `{other}` (expected `human`, `json`, or `markdown`)"
            ),
        }),
    }
}

fn milestone_from_trace_record(record: &Value) -> Option<(Value, String)> {
    let seq = record.get("seq").and_then(Value::as_u64);

    // Primary wire format: flattened `TraceRecord` with `kind` tag (`starness_runtime::trace`).
    if let Some(kind) = record.get("kind").and_then(Value::as_str) {
        match kind {
            "started" => {
                let states: Vec<&str> = record
                    .get("states")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let joined = states.join(", ");
                return Some((
                    json!({ "kind": "started", "seq": seq, "states": states }),
                    format!("-> started [{joined}]"),
                ));
            }
            "transition" => {
                let event_name = record
                    .get("event")
                    .and_then(|e| e.get("type").or(Some(e)))
                    .and_then(Value::as_str)
                    .unwrap_or("event");
                let to: Vec<&str> = record
                    .get("to")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let to_str = to.join(", ");
                return Some((
                    json!({ "kind": "transition", "seq": seq, "event": event_name, "to": to }),
                    format!("-> event `{event_name}` => [{to_str}]"),
                ));
            }
            "service_started" => {
                let service = record
                    .get("src")
                    .or_else(|| record.get("service"))
                    .and_then(Value::as_str)
                    .unwrap_or("invoke");
                let state = record.get("state").and_then(Value::as_str).unwrap_or("");
                let human = if state.is_empty() {
                    format!(".. invoking `{service}`")
                } else {
                    format!(".. invoking `{service}` in `{state}`")
                };
                return Some((
                    json!({ "kind": "invoking", "seq": seq, "service": service, "state": state }),
                    human,
                ));
            }
            "service_finished" => {
                let service = record
                    .get("src")
                    .or_else(|| record.get("service"))
                    .and_then(Value::as_str)
                    .unwrap_or("invoke");
                let ok = record.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let dur = record.get("duration_ms").and_then(Value::as_u64);
                let dur_suffix = dur.map(|d| format!(" ({d}ms)")).unwrap_or_default();
                let status = if ok { "ok" } else { "error" };
                return Some((
                    json!({
                        "kind": "service_finished",
                        "seq": seq,
                        "service": service,
                        "ok": ok,
                        "duration_ms": dur
                    }),
                    format!("<- `{service}` {status}{dur_suffix}"),
                ));
            }
            "usage_recorded" => {
                let model = record.get("model").and_then(Value::as_str).unwrap_or("model");
                let total_tok = record
                    .get("tokens")
                    .and_then(|t| t.get("total_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cost = record
                    .get("metered_cost_usd")
                    .or_else(|| record.get("equivalent_cost_usd"))
                    .and_then(Value::as_f64);
                let cost_str = cost
                    .map(starness_runtime::format_usd)
                    .unwrap_or_else(|| "unpriced".to_owned());
                return Some((
                    json!({
                        "kind": "usage",
                        "seq": seq,
                        "model": model,
                        "total_tokens": total_tok,
                        "cost_usd": cost
                    }),
                    format!(
                        "   usage {model}: {} tok ({cost_str})",
                        starness_runtime::format_count(total_tok)
                    ),
                ));
            }
            "error" => {
                let msg = record
                    .get("message")
                    .or_else(|| record.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                return Some((
                    json!({ "kind": "error", "seq": seq, "message": msg }),
                    format!("!! error: {msg}"),
                ));
            }
            "stopped" => {
                let states: Vec<&str> = record
                    .get("states")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                return Some((
                    json!({ "kind": "stopped", "seq": seq, "states": states }),
                    format!("-> stopped [{}]", states.join(", ")),
                ));
            }
            _ => return None,
        }
    }

    // Legacy nested `record["event"]` fallback for older control-plane test fixtures.
    let ev = record.get("event")?;
    if let Some(obj) = ev.as_object() {
        if let Some(entered) = obj.get("StateEntered").or_else(|| obj.get("state_entered")) {
            let state = entered
                .get("state")
                .and_then(Value::as_str)
                .or_else(|| entered.as_str())
                .unwrap_or("?");
            return Some((
                json!({ "kind": "state_entered", "seq": seq, "state": state }),
                format!("-> state `{state}`"),
            ));
        }
        if let Some(inv) = obj.get("InvokeStarted").or_else(|| obj.get("invoke_started")) {
            let service = inv
                .get("service")
                .or_else(|| inv.get("src"))
                .and_then(Value::as_str)
                .unwrap_or("invoke");
            return Some((
                json!({ "kind": "invoking", "seq": seq, "service": service }),
                format!(".. invoking `{service}`"),
            ));
        }
        if let Some(tr) = obj.get("Transition").or_else(|| obj.get("transition")) {
            let event_name = tr.get("event").and_then(Value::as_str).unwrap_or("event");
            return Some((
                json!({ "kind": "transition", "seq": seq, "event": event_name }),
                format!("-> event `{event_name}`"),
            ));
        }
    }
    None
}

fn build_next_commands(
    machine: &str,
    inst_id: &str,
    snap: &Value,
) -> Vec<String> {
    let status = snap.get("status").and_then(Value::as_str).unwrap_or("");
    let mut cmds = Vec::new();
    if status == "waiting" {
        if let Some(accepted) = snap.get("accepted_events").and_then(Value::as_array) {
            for ev in accepted {
                if let Some(name) = ev.get("name").and_then(Value::as_str) {
                    if let Some(schema) = ev.get("payload_schema")
                        && let Some(skel) = crate::event_payload_skeleton(schema)
                    {
                        cmds.push(format!(
                            "starness cloud send {machine} {inst_id} {name} --payload '{skel}'"
                        ));
                    } else {
                        cmds.push(format!("starness cloud send {machine} {inst_id} {name}"));
                    }
                }
            }
        } else if let Some(allowed) = snap.get("allowed_events").and_then(Value::as_array) {
            for ev in allowed {
                if let Some(name) = ev.as_str() {
                    cmds.push(format!("starness cloud send {machine} {inst_id} {name}"));
                }
            }
        }
    }
    if matches!(status, "active" | "waiting") {
        cmds.push(format!("starness cloud logs {machine} {inst_id} --follow"));
    }
    cmds
}

fn emit_milestone(
    milestone: &Value,
    human_line: &str,
    milestones: &mut Vec<Value>,
    json_mode: bool,
    markdown_mode: bool,
    stream: bool,
) {
    milestones.push(milestone.clone());
    if json_mode && stream {
        if let Ok(line) = serde_json::to_string(milestone) {
            println!("{line}");
        }
    } else if !json_mode && !markdown_mode {
        println!("{human_line}");
    }
}

fn print_boundary_summary(
    machine: &str,
    inst_id: &str,
    instance_url: Option<&str>,
    snap: &Value,
) {
    let status = snap.get("status").and_then(Value::as_str).unwrap_or("-");
    let active_states: Vec<String> = snap
        .get("active_states")
        .or_else(|| snap.get("states"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let is_error_term =
        status == "failed" || starness_ir::is_error_terminal_state(&active_states);
    if is_error_term {
        println!("Status   : {status} (error terminal)");
    } else {
        println!("Status   : {status}");
    }
    if !active_states.is_empty() {
        println!("States   : {}", active_states.join(", "));
    }
    if let Some(descs) = snap
        .get("active_state_descriptions")
        .and_then(Value::as_object)
    {
        for (sid, d) in descs {
            if let Some(desc_str) = d.as_str() {
                println!("Desc     : {sid} — {desc_str}");
            }
        }
    }
    if let Some(wake_ms) = snap.get("next_wake_at_epoch_ms").and_then(Value::as_i64) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        println!(
            "Wakes at : in {} ({wake_ms} epoch ms)",
            crate::format_countdown_ms(wake_ms - now_ms)
        );
    }
    if status == "waiting" {
        if let Some(accepted) = snap.get("accepted_events").and_then(Value::as_array)
            && !accepted.is_empty()
        {
            println!("Accepted events:");
            for ev in accepted {
                let name = ev.get("name").and_then(Value::as_str).unwrap_or("?");
                let desc = ev.get("description").and_then(Value::as_str);
                let schema_hint = ev
                    .get("payload_schema")
                    .map(|s| format!(" payload_schema={s}"))
                    .unwrap_or_default();
                match desc {
                    Some(d) => println!("  - {name} ({d}){schema_hint}"),
                    None => println!("  - {name}{schema_hint}"),
                }
            }
        } else if let Some(allowed) = snap.get("allowed_events").and_then(Value::as_array)
            && !allowed.is_empty()
        {
            let names: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
            println!("Accepted events: {}", names.join(", "));
        }
    }
    if status != "active" {
        if let Some(ctx) = snap.get("context") {
            println!("Context  : {ctx}");
        }
        if let Some(usage) = snap.get("usage") {
            println!("Usage    : {usage}");
        }
    }
    if let Some(url) = instance_url {
        println!("URL      : {url}");
    }
    let next_cmds = build_next_commands(machine, inst_id, snap);
    if !next_cmds.is_empty() {
        println!("Next:");
        for cmd in next_cmds {
            println!("  {cmd}");
        }
    }
}

async fn exec_run(args: CloudRunArgs) -> Result<(), CloudError> {
    let (json_mode, markdown_mode) = resolve_cloud_output_mode(args.json, args.format.as_deref())?;
    if args.input.is_some() && args.context.is_some() {
        return Err(CloudError::InvalidInput {
            code: "conflicting_arguments",
            message: "cannot pass both `--input` and `--context`".to_owned(),
        });
    }
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), json_mode)?;
    let machine = validate_path_segment("statechart", &args.machine)?;
    let input_val = match args.input.as_deref() {
        Some(raw) => Some(parse_json_object_arg("--input", raw)?),
        None => None,
    };
    let context_val = match args.context.as_deref() {
        Some(raw) => Some(parse_json_object_arg("--context", raw)?),
        None => None,
    };
    if let Some(ref id) = args.id {
        validate_path_segment("instance id", id)?;
    }

    let timeout_ms = args.timeout_ms.unwrap_or(60_000);
    let client = build_http_client(Some(Duration::from_millis(timeout_ms.saturating_add(15_000))))?;
    let project_id = resolve_workspace_id(&client, &cfg, args.workspace.as_deref(), None, false).await?;

    let create_url = format!(
        "{}/v1/projects/{project_id}/statecharts/{machine}/instances",
        cfg.base_url
    );
    let mut body = Map::new();
    if let Some(id) = args.id.clone() {
        body.insert("id".to_owned(), Value::String(id));
    }
    if let Some(input) = input_val {
        body.insert("input".to_owned(), input);
    }
    if let Some(context) = context_val {
        body.insert("context".to_owned(), context);
    }
    if args.idempotent {
        body.insert("idempotent".to_owned(), Value::Bool(true));
    }

    let mut snap = send_json_request(
        client
            .post(&create_url)
            .bearer_auth(cfg.token.expose_secret())
            .json(&Value::Object(body)),
    )
    .await?;

    let inst_id = snap
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("-")
        .to_owned();
    let instance_url = snap
        .get("instance_url")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut milestones: Vec<Value> = Vec::new();
    let created_milestone = json!({
        "kind": "created",
        "instance_id": inst_id,
        "statechart": machine,
        "instance_url": instance_url,
    });
    let created_line = match instance_url.as_deref() {
        Some(u) => format!("Created  : {inst_id} ({u})"),
        None => format!("Created  : {inst_id}"),
    };
    emit_milestone(
        &created_milestone,
        &created_line,
        &mut milestones,
        json_mode,
        markdown_mode,
        args.stream,
    );

    let mut detached_by_sigint = false;
    if !args.detach && !snapshot_matches_until(&snap, &args.until) && inst_id != "-" {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let inspect_url = format!(
            "{}/v1/projects/{project_id}/statecharts/{machine}/instances/{inst_id}",
            cfg.base_url
        );
        let trace_url = format!(
            "{}/v1/projects/{project_id}/statecharts/{machine}/instances/{inst_id}/trace?after=0&follow=true",
            cfg.base_url
        );
        let stream_client = build_http_client(None)?;

        let mut poll_interval = Duration::from_millis(200);
        let sse_resp = tokio::select! {
            res = stream_client
                .get(&trace_url)
                .bearer_auth(cfg.token.expose_secret())
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .send() => res.ok().filter(|r| r.status().is_success()),
            _ = tokio::signal::ctrl_c() => {
                detached_by_sigint = true;
                None
            }
            _ = tokio::time::sleep_until(deadline) => None,
        };

        if let Some(mut resp) = sse_resp {
            let mut decoder = SseDecoder::default();
            let mut next_poll = tokio::time::Instant::now() + poll_interval;
            while tokio::time::Instant::now() < deadline && !detached_by_sigint {
                tokio::select! {
                    chunk = resp.chunk() => {
                        match chunk {
                            Ok(Some(bytes)) => {
                                for frame in decoder.push(&bytes) {
                                    if let Ok(rec) = serde_json::from_str::<Value>(&frame)
                                        && let Some((m_val, m_line)) = milestone_from_trace_record(&rec)
                                    {
                                        emit_milestone(
                                            &m_val,
                                            &m_line,
                                            &mut milestones,
                                            json_mode,
                                            markdown_mode,
                                            args.stream,
                                        );
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                    _ = tokio::time::sleep_until(next_poll) => {
                        if let Ok(updated) = send_json_request(
                            client.get(&inspect_url).bearer_auth(cfg.token.expose_secret()),
                        ).await {
                            snap = updated;
                            if snapshot_matches_until(&snap, &args.until) {
                                break;
                            }
                        }
                        poll_interval = (poll_interval * 2).min(Duration::from_millis(1000));
                        next_poll = tokio::time::Instant::now() + poll_interval;
                    }
                    _ = tokio::signal::ctrl_c() => {
                        detached_by_sigint = true;
                        break;
                    }
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
        }

        if !detached_by_sigint
            && !snapshot_matches_until(&snap, &args.until)
            && let Ok(updated) = send_json_request(
                client.get(&inspect_url).bearer_auth(cfg.token.expose_secret()),
            )
            .await
        {
            snap = updated;
        }
    }

    let settled = snapshot_matches_until(&snap, &args.until);
    let status_str = snap.get("status").and_then(Value::as_str).unwrap_or("active");
    let final_milestone = json!({
        "kind": if detached_by_sigint { "detached" } else { status_str },
        "instance_id": inst_id,
        "status": status_str,
        "settled": settled,
        "instance_url": instance_url,
        "accepted_events": snap.get("accepted_events").cloned().unwrap_or(Value::Null),
        "next_wake_at_epoch_ms": snap.get("next_wake_at_epoch_ms").cloned().unwrap_or(Value::Null),
    });
    if json_mode && args.stream {
        if let Ok(line) = serde_json::to_string(&final_milestone) {
            println!("{line}");
        }
        return Ok(());
    }
    milestones.push(final_milestone);

    let next_commands = build_next_commands(&machine, &inst_id, &snap);
    let mut enveloped = ensure_headless_envelope(snap.clone());
    if let Some(obj) = enveloped.as_object_mut() {
        obj.insert("settled".to_owned(), json!(settled));
        obj.insert("detached".to_owned(), json!(args.detach || detached_by_sigint));
        obj.insert("milestones".to_owned(), json!(milestones));
        obj.insert("next_commands".to_owned(), json!(next_commands));
        if let Some(ref url) = instance_url {
            obj.entry("instance_url".to_owned())
                .or_insert_with(|| json!(url));
        }
    }

    if json_mode {
        return print_json_stdout(&enveloped);
    }

    if markdown_mode {
        print!(
            "{}",
            starness_runtime::render_instance_agent_markdown(&machine, &inst_id, &snap)
        );
        return Ok(());
    }

    if detached_by_sigint {
        println!("Detached : {inst_id} (still running in Starness Cloud)");
    }
    print_boundary_summary(&machine, &inst_id, instance_url.as_deref(), &snap);
    Ok(())
}

fn format_trace_record_line(record: &Value) -> String {
    let seq = record
        .get("seq")
        .and_then(Value::as_u64)
        .map(|s| format!("#{s}"))
        .unwrap_or_else(|| "#?".to_owned());
    let kind = record
        .get("kind")
        .and_then(Value::as_str)
        .or_else(|| {
            record.get("event").and_then(|ev| {
                ev.as_str()
                    .or_else(|| ev.as_object().and_then(|o| o.keys().next()).map(String::as_str))
            })
        })
        .unwrap_or("event");
    format!("{seq} {kind} {record}")
}

/// Incremental SSE `data:` frame decoder.
///
/// Buffers raw bytes until `\n` before decoding UTF-8 because TCP/HTTP chunks can split a
/// multibyte UTF-8 code point across chunk boundaries. Since `0x0A` never appears inside a
/// multibyte UTF-8 sequence, line-delimited decoding preserves split characters without
/// spurious U+FFFD replacement.
#[derive(Default)]
struct SseDecoder {
    raw_buf: Vec<u8>,
    pending_data: Vec<String>,
}

impl SseDecoder {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.raw_buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(nl_pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.raw_buf.drain(..=nl_pos).collect();
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            if line_bytes.is_empty() {
                if !self.pending_data.is_empty() {
                    frames.push(std::mem::take(&mut self.pending_data).join("\n"));
                }
                continue;
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(rest) = line.strip_prefix("data:") {
                let data = rest.strip_prefix(' ').unwrap_or(rest);
                self.pending_data.push(data.to_owned());
            }
        }
        frames
    }
}

async fn exec_logs(args: CloudLogsArgs) -> Result<(), CloudError> {
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), args.json)?;
    let machine = validate_path_segment("machine", &args.machine)?;
    let instance_id = validate_path_segment("instance_id", &args.instance_id)?;
    let timeout = if args.follow {
        None
    } else {
        Some(Duration::from_secs(30))
    };
    let client = build_http_client(timeout)?;
    let ws_id = resolve_workspace_id(&client, &cfg, args.workspace.as_deref(), None, false).await?;

    if !args.follow {
        let url = format!(
            "{}/v1/projects/{ws_id}/statecharts/{machine}/instances/{instance_id}/trace?after={}&format=jsonl&follow=false",
            cfg.base_url, args.after
        );
        let resp = tokio::select! {
            res = client
                .get(&url)
                .bearer_auth(cfg.token.expose_secret())
                .send() => res.map_err(|e| CloudError::Transport {
                    message: format!("HTTP request failed: {e}"),
                })?,
            _ = tokio::signal::ctrl_c() => return Err(CloudError::Interrupted),
        };
        if !resp.status().is_success() {
            return Err(parse_api_error(resp).await);
        }
        let body_text = resp.text().await.map_err(|e| CloudError::Transport {
            message: format!("failed reading trace body: {e}"),
        })?;
        let mut all_records = Vec::new();
        for line in body_text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let rec: Value = serde_json::from_str(trimmed).map_err(|e| CloudError::Transport {
                message: format!("invalid JSONL trace record: {e}"),
            })?;
            all_records.push(rec);
        }
        let total_returned = all_records.len();
        let (records, truncated) = if args.limit > 0 && all_records.len() > args.limit {
            all_records.truncate(args.limit);
            (all_records, true)
        } else {
            (all_records, false)
        };
        let last_seq = records
            .last()
            .and_then(|r| r.get("seq"))
            .and_then(Value::as_u64);

        if args.json {
            let out = json!({
                "schema_version": HEADLESS_SCHEMA_VERSION,
                "ok": true,
                "workspace_id": ws_id,
                "machine": machine,
                "instance_id": instance_id,
                "after": args.after,
                "count": records.len(),
                "total_available": total_returned,
                "truncated": truncated,
                "next_after": last_seq,
                "records": records,
            });
            return print_json_stdout(&out);
        }
        for rec in &records {
            println!("{}", format_trace_record_line(rec));
        }
        return Ok(());
    }

    let url = format!(
        "{}/v1/projects/{ws_id}/statecharts/{machine}/instances/{instance_id}/trace?after={}&follow=true",
        cfg.base_url, args.after
    );
    let mut resp = tokio::select! {
        res = client
            .get(&url)
            .bearer_auth(cfg.token.expose_secret())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send() => res.map_err(|e| CloudError::Transport {
                message: format!("HTTP request failed: {e}"),
            })?,
        _ = tokio::signal::ctrl_c() => return Err(CloudError::Interrupted),
    };
    if !resp.status().is_success() {
        return Err(parse_api_error(resp).await);
    }

    let mut decoder = SseDecoder::default();
    let mut stdout = std::io::stdout().lock();
    loop {
        let next_chunk = tokio::select! {
            chunk = resp.chunk() => chunk.map_err(|e| CloudError::Transport {
                message: format!("SSE stream read error: {e}"),
            })?,
            _ = tokio::signal::ctrl_c() => return Err(CloudError::Interrupted),
        };
        let Some(bytes) = next_chunk else {
            break;
        };
        for data in decoder.push(&bytes) {
            let parsed = serde_json::from_str::<Value>(&data)
                .unwrap_or_else(|_| json!({ "raw": data }));
            let write_res = if args.json {
                let line = json!({
                    "schema_version": HEADLESS_SCHEMA_VERSION,
                    "ok": true,
                    "workspace_id": ws_id,
                    "machine": machine,
                    "instance_id": instance_id,
                    "record": parsed,
                });
                writeln!(stdout, "{line}").and_then(|()| stdout.flush())
            } else {
                writeln!(stdout, "{}", format_trace_record_line(&parsed))
                    .and_then(|()| stdout.flush())
            };
            if let Err(err) = write_res {
                // Treat downstream pipe closure (e.g. `starness cloud logs -f | head`) as a
                // clean stop rather than a transport error.
                if err.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(CloudError::Transport {
                    message: format!("failed writing trace output: {err}"),
                });
            }
        }
    }
    Ok(())
}

fn is_safe_browser_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with("https://") || trimmed.starts_with("http://")
}

fn open_browser(url: &str) {
    let trimmed = url.trim();
    if !is_safe_browser_url(trimmed) {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(trimmed).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(trimmed).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", trimmed])
            .spawn();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = trimmed;
    }
}

async fn exec_login(args: LoginArgs) -> Result<(), CloudError> {
    let store = OsKeyringTokenStore;
    exec_login_with_store(args, &store).await
}

async fn exec_login_with_store(args: LoginArgs, store: &dyn TokenStore) -> Result<(), CloudError> {
    let base_url = resolve_cloud_base_url(args.cloud_url.as_deref());

    if args.status {
        let auth_source = match resolve_cloud_config_with_store(
            args.cloud_url.as_deref(),
            args.json,
            store,
        ) {
            Ok((_, src)) => Some(src),
            Err(CloudError::AuthRequired { .. }) => None,
            Err(other) => return Err(other),
        };
        let authenticated = auth_source.is_some();
        if args.json {
            let out = json!({
                "schema_version": HEADLESS_SCHEMA_VERSION,
                "ok": true,
                "authenticated": authenticated,
                "source": auth_source.map(TokenSource::as_str),
                "cloud_url": base_url,
            });
            return print_json_stdout(&out);
        }
        if let Some(src) = auth_source {
            println!("Authenticated with {base_url} (source: {})", src.as_str());
        } else {
            println!("Not authenticated with {base_url}. Run `starness login` to sign in.");
        }
        return Ok(());
    }

    let client = build_http_client(Some(Duration::from_secs(30)))?;
    let device_url = format!("{base_url}/v1/auth/device");
    let device_resp = send_json_request(
        client
            .post(&device_url)
            .json(&json!({ "client_id": "starness-cli" })),
    )
    .await?;

    let device_code = device_resp
        .get("device_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::Transport {
            message: "device authorization response missing `device_code`".to_owned(),
        })?
        .to_owned();
    let user_code = device_resp
        .get("user_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::Transport {
            message: "device authorization response missing `user_code`".to_owned(),
        })?
        .to_owned();
    let verification_uri = device_resp
        .get("verification_uri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CloudError::Transport {
            message: "device authorization response missing `verification_uri`".to_owned(),
        })?
        .to_owned();
    let verification_uri_complete = device_resp
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let expires_in = device_resp
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(600);
    let mut poll_interval = if let Some(ms) = device_resp.get("interval_ms").and_then(Value::as_u64)
    {
        Duration::from_millis(ms.max(1))
    } else {
        let secs = device_resp
            .get("interval")
            .and_then(Value::as_u64)
            .unwrap_or(5);
        Duration::from_secs(secs)
    };

    let open_target = verification_uri_complete
        .as_deref()
        .unwrap_or(verification_uri.as_str());

    if args.json {
        // Keep stdout pure for the final `schema_version: 1` JSON envelope; send interactive
        // verification prompts to stderr so scripts and coding agents can parse stdout cleanly.
        eprintln!("To sign in, open: {open_target}");
        eprintln!("Verification code: {user_code}");
    } else {
        println!("Open the following URL in your browser to authorize Starness CLI:");
        println!("  {open_target}");
        println!("Enter verification code: {user_code}");
        if !args.no_browser && std::io::stdin().is_terminal() {
            open_browser(open_target);
        }
    }

    let token_url = format!("{base_url}/v1/auth/device/token");
    let deadline = Instant::now() + Duration::from_secs(expires_in.max(1));

    loop {
        if Instant::now() >= deadline {
            return Err(CloudError::Api {
                status: 400,
                code: "expired_token".to_owned(),
                message: "device authorization code expired before approval".to_owned(),
            });
        }

        if !poll_interval.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(poll_interval) => {}
                _ = tokio::signal::ctrl_c() => return Err(CloudError::Interrupted),
            }
        }

        let resp = tokio::select! {
            res = client
                .post(&token_url)
                .json(&json!({
                    "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                    "device_code": device_code,
                }))
                .send() => res.map_err(|e| CloudError::Transport {
                    message: format!("device token poll failed: {e}"),
                })?,
            _ = tokio::signal::ctrl_c() => return Err(CloudError::Interrupted),
        };

        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            let parsed: Value =
                serde_json::from_str(&body_text).map_err(|e| CloudError::Transport {
                    message: format!("invalid JSON from device token endpoint: {e}"),
                })?;
            let access_token = parsed
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CloudError::Transport {
                    message: "device token response missing `access_token`".to_owned(),
                })?;

            // Wrap the bearer token immediately in `SecretString` and persist it in the OS
            // keyring (`starness.cloud`) without ever printing token bytes to stdout or stderr.
            let secret = SecretString::from(access_token.to_owned());
            store.set(&secret)?;

            let org = parsed.get("org").cloned();
            if args.json {
                let mut out = Map::new();
                out.insert("schema_version".to_owned(), json!(HEADLESS_SCHEMA_VERSION));
                out.insert("ok".to_owned(), json!(true));
                out.insert("authenticated".to_owned(), json!(true));
                out.insert("storage".to_owned(), json!("keyring"));
                out.insert("service".to_owned(), json!(CLOUD_KEYRING_SERVICE));
                out.insert("cloud_url".to_owned(), json!(base_url));
                out.insert("verification_uri".to_owned(), json!(verification_uri));
                out.insert("user_code".to_owned(), json!(user_code));
                if let Some(org_val) = org {
                    out.insert("org".to_owned(), org_val);
                }
                return print_json_stdout(&Value::Object(out));
            }
            println!(
                "Authenticated with {base_url}. Token stored in OS keyring (`{CLOUD_KEYRING_SERVICE}`)."
            );
            return Ok(());
        }

        let err_parsed = serde_json::from_str::<Value>(&body_text).ok();
        let err_code = err_parsed
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("api_error");

        match err_code {
            "authorization_pending" => continue,
            "slow_down" => {
                // RFC 8628 section 3.5: increase polling interval by 5 seconds on `slow_down`
                // (or +50 ms when a test stub configured a sub-second interval).
                let bump = if poll_interval >= Duration::from_secs(1) {
                    Duration::from_secs(5)
                } else {
                    Duration::from_millis(50)
                };
                poll_interval += bump;
                continue;
            }
            "expired_token" | "access_denied" => {
                let msg = err_parsed
                    .as_ref()
                    .and_then(|v| v.get("message").or_else(|| v.get("error_description")))
                    .and_then(Value::as_str)
                    .unwrap_or(err_code)
                    .to_owned();
                return Err(CloudError::Api {
                    status: status.as_u16(),
                    code: err_code.to_owned(),
                    message: msg,
                });
            }
            _ => {
                let msg = err_parsed
                    .as_ref()
                    .and_then(|v| v.get("message").or_else(|| v.get("error_description")))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("HTTP {}: {}", status.as_u16(), body_text.trim()));
                return Err(CloudError::Api {
                    status: status.as_u16(),
                    code: err_code.to_owned(),
                    message: msg,
                });
            }
        }
    }
}

async fn exec_logout(args: LogoutArgs) -> Result<(), CloudError> {
    let store = OsKeyringTokenStore;
    exec_logout_with_store(args, &store)
}

fn exec_logout_with_store(args: LogoutArgs, store: &dyn TokenStore) -> Result<(), CloudError> {
    let removed = store.delete()?;
    if args.json {
        let out = json!({
            "schema_version": HEADLESS_SCHEMA_VERSION,
            "ok": true,
            "logged_out": true,
            "removed": removed,
            "service": CLOUD_KEYRING_SERVICE,
        });
        return print_json_stdout(&out);
    }
    if removed {
        println!("Removed Starness Cloud token from OS keyring (`{CLOUD_KEYRING_SERVICE}`).");
    } else {
        println!("No Starness Cloud token was stored in OS keyring (`{CLOUD_KEYRING_SERVICE}`).");
    }
    Ok(())
}

async fn exec_send(args: CloudSendArgs) -> Result<(), CloudError> {
    let (json_mode, markdown_mode) = resolve_cloud_output_mode(args.json, args.format.as_deref())?;
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), json_mode)?;
    let machine = validate_path_segment("machine", &args.machine)?;
    let instance_id = validate_path_segment("instance_id", &args.instance_id)?;
    let event_name = args.event.trim();
    if event_name.is_empty() {
        return Err(CloudError::InvalidInput {
            code: "invalid_event",
            message: "event name must not be empty".to_owned(),
        });
    }

    let mut body = match args.payload.as_deref() {
        Some(raw) => match parse_json_object_arg("--payload", raw)? {
            Value::Object(map) => map,
            _ => unreachable!("parse_json_object_arg guarantees Value::Object"),
        },
        None => Map::new(),
    };
    body.insert("type".to_owned(), Value::String(event_name.to_owned()));

    let client = build_http_client(Some(Duration::from_secs(30)))?;
    let ws_id = resolve_workspace_id(&client, &cfg, args.workspace.as_deref(), None, false).await?;

    let url = format!(
        "{}/v1/workspaces/{ws_id}/machines/{machine}/instances/{instance_id}/events",
        cfg.base_url
    );
    let payload = send_json_request(
        client
            .post(&url)
            .bearer_auth(cfg.token.expose_secret())
            .json(&Value::Object(body)),
    )
    .await?;
    let next_commands = build_next_commands(&machine, &instance_id, &payload);
    let mut enveloped = ensure_headless_envelope(payload.clone());
    if let Some(obj) = enveloped.as_object_mut()
        && !next_commands.is_empty()
    {
        obj.insert("next_commands".to_owned(), json!(next_commands));
    }

    if json_mode {
        return print_json_stdout(&enveloped);
    }

    if markdown_mode {
        print!(
            "{}",
            starness_runtime::render_instance_agent_markdown(&machine, &instance_id, &payload)
        );
        return Ok(());
    }

    let status = enveloped
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("-");
    println!("Sent {event_name} -> {machine}/{instance_id} (status: {status})");
    let instance_url = payload.get("instance_url").and_then(Value::as_str);
    print_boundary_summary(&machine, &instance_id, instance_url, &payload);
    Ok(())
}

/// RAII guard that disables terminal echo on Unix TTY stdin while reading a secret value
/// and restores the original `termios` attributes on drop (including error or panic unwind).
#[cfg(unix)]
struct EchoOffGuard {
    orig: Option<libc::termios>,
}

#[cfg(unix)]
impl EchoOffGuard {
    fn enter_if_tty(is_tty: bool) -> Self {
        if !is_tty {
            return Self { orig: None };
        }
        // SAFETY: `tcgetattr` initializes `orig` on success for `STDIN_FILENO`.
        unsafe {
            let mut orig = std::mem::MaybeUninit::<libc::termios>::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, orig.as_mut_ptr()) != 0 {
                return Self { orig: None };
            }
            let orig = orig.assume_init();
            let mut no_echo = orig;
            no_echo.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &no_echo) != 0 {
                return Self { orig: None };
            }
            Self { orig: Some(orig) }
        }
    }
}

#[cfg(unix)]
impl Drop for EchoOffGuard {
    fn drop(&mut self) {
        if let Some(orig) = &self.orig {
            // SAFETY: restoring previously captured `termios` attributes on `STDIN_FILENO`.
            unsafe {
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, orig);
            }
        }
    }
}

#[cfg(not(unix))]
struct EchoOffGuard;

#[cfg(not(unix))]
impl EchoOffGuard {
    fn enter_if_tty(_is_tty: bool) -> Self {
        Self
    }
}

fn scrub_secret_from_error(err: CloudError, secret: &str) -> CloudError {
    if secret.is_empty() {
        return err;
    }
    let scrub = |s: String| s.replace(secret, "[REDACTED]");
    match err {
        CloudError::AuthRequired { message } => CloudError::AuthRequired {
            message: scrub(message),
        },
        CloudError::InvalidInput { code, message } => CloudError::InvalidInput {
            code,
            message: scrub(message),
        },
        CloudError::Bundle { code, message } => CloudError::Bundle {
            code,
            message: scrub(message),
        },
        CloudError::MissingSecrets {
            message,
            missing,
            secrets_url,
        } => CloudError::MissingSecrets {
            message: scrub(message),
            missing,
            secrets_url,
        },
        CloudError::Api {
            status,
            code,
            message,
        } => CloudError::Api {
            status,
            code,
            message: scrub(message),
        },
        CloudError::Transport { message } => CloudError::Transport {
            message: scrub(message),
        },
        CloudError::Interrupted => CloudError::Interrupted,
    }
}

/// Reads a workspace secret value strictly from `--from-env` or stdin.
///
/// Accepting a secret value as a positional CLI argument would expose plaintext credentials in
/// `ps` output, shell history, and audit logs. Wrapping the value immediately in `SecretString`
/// ensures accidental `Debug` formatting never leaks secret bytes.
fn read_secret_value(from_env: Option<&str>) -> Result<SecretString, CloudError> {
    let raw = if let Some(env_var) = from_env {
        let var_name = env_var.trim();
        if var_name.is_empty() {
            return Err(CloudError::InvalidInput {
                code: "invalid_env_var",
                message: "`--from-env` variable name must not be empty".to_owned(),
            });
        }
        std::env::var(var_name).map_err(|_| CloudError::InvalidInput {
            code: "missing_env_var",
            message: format!("environment variable `{var_name}` is not set"),
        })?
    } else {
        let is_tty = std::io::stdin().is_terminal();
        if is_tty {
            eprintln!("Enter secret value and press Ctrl-D (EOF):");
        }
        let _echo_guard = EchoOffGuard::enter_if_tty(is_tty);
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| CloudError::Transport {
                message: format!("failed reading secret value from stdin: {e}"),
            })?;
        drop(_echo_guard);
        if is_tty {
            eprintln!();
        }
        // Strip a single trailing newline so `printf '%s\n' ... | starness cloud secrets set`
        // does not embed a line ending in API keys.
        if buf.ends_with('\n') {
            buf.pop();
            if buf.ends_with('\r') {
                buf.pop();
            }
        }
        buf
    };

    if raw.is_empty() {
        return Err(CloudError::InvalidInput {
            code: "empty_secret_value",
            message: "secret value must not be empty".to_owned(),
        });
    }
    Ok(SecretString::from(raw))
}

async fn exec_secrets(action: CloudSecretsCommand) -> Result<(), CloudError> {
    match action {
        CloudSecretsCommand::List {
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!("{}/v1/workspaces/{ws_id}/secrets", cfg.base_url);
            let payload = send_json_request(
                client
                    .get(&url)
                    .bearer_auth(cfg.token.expose_secret()),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            let secrets = enveloped
                .get("secrets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if secrets.is_empty() {
                println!("No secrets stored in workspace {ws_id}.");
            } else {
                for item in &secrets {
                    let name = item
                        .get("name")
                        .or_else(|| item.get("secret_name"))
                        .and_then(Value::as_str)
                        .unwrap_or("-");
                    let kind = item
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("workflow");
                    println!("  {name:<32}  {kind}");
                }
            }
            Ok(())
        }
        CloudSecretsCommand::Set {
            name,
            from_env,
            kind,
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let safe_name = validate_path_segment("secret name", &name)?;
            let secret_val = read_secret_value(from_env.as_deref())?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!(
                "{}/v1/workspaces/{ws_id}/secrets/{safe_name}",
                cfg.base_url
            );
            let payload = send_json_request(
                client
                    .put(&url)
                    .bearer_auth(cfg.token.expose_secret())
                    .json(&json!({
                        "value": secret_val.expose_secret(),
                        "kind": kind.as_str(),
                    })),
            )
            .await
            .map_err(|err| scrub_secret_from_error(err, secret_val.expose_secret()))?;
            // Strip any unexpected `value` field defensively so plaintext secret bytes can never
            // be echoed to stdout even if a misbehaving proxy reflects request fields.
            let mut enveloped = ensure_headless_envelope(payload);
            if let Some(obj) = enveloped.as_object_mut() {
                obj.remove("value");
                obj.entry("name".to_owned())
                    .or_insert_with(|| Value::String(safe_name.clone()));
                obj.entry("kind".to_owned())
                    .or_insert_with(|| Value::String(kind.as_str().to_owned()));
                obj.entry("workspace_id".to_owned())
                    .or_insert_with(|| Value::String(ws_id.clone()));
            }
            if json {
                return print_json_stdout(&enveloped);
            }
            println!(
                "Stored secret `{safe_name}` (kind: {}) in workspace {ws_id}.",
                kind.as_str()
            );
            Ok(())
        }
        CloudSecretsCommand::Delete {
            name,
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let safe_name = validate_path_segment("secret name", &name)?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!(
                "{}/v1/workspaces/{ws_id}/secrets/{safe_name}",
                cfg.base_url
            );
            let payload = send_json_request(
                client
                    .delete(&url)
                    .bearer_auth(cfg.token.expose_secret()),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            println!("Deleted secret `{safe_name}` from workspace {ws_id}.");
            Ok(())
        }
    }
}

async fn exec_triggers(action: CloudTriggersCommand) -> Result<(), CloudError> {
    match action {
        CloudTriggersCommand::List {
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!("{}/v1/workspaces/{ws_id}/triggers", cfg.base_url);
            let payload = send_json_request(
                client
                    .get(&url)
                    .bearer_auth(cfg.token.expose_secret()),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            let triggers = enveloped
                .get("triggers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if triggers.is_empty() {
                println!("No triggers configured in workspace {ws_id}.");
            } else {
                for item in &triggers {
                    let id = item
                        .get("trigger_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("-");
                    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("-");
                    let machine = item.get("machine").and_then(Value::as_str).unwrap_or("-");
                    println!("  {id}  {kind:<10}  {machine}");
                }
            }
            Ok(())
        }
        CloudTriggersCommand::Create {
            machine,
            kind,
            event,
            preset,
            cron,
            timezone,
            context,
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let safe_machine = validate_path_segment("machine", &machine)?;
            let resolved_kind = kind.unwrap_or(if cron.is_some() {
                TriggerKindArg::Cron
            } else {
                TriggerKindArg::Webhook
            });
            if resolved_kind == TriggerKindArg::Cron && cron.as_deref().is_none_or(|c| c.trim().is_empty()) {
                return Err(CloudError::InvalidInput {
                    code: "missing_cron_expression",
                    message: "cron triggers require `--cron <EXPR>`".to_owned(),
                });
            }
            let initial_context = match context.as_deref() {
                Some(raw) => Some(parse_json_object_arg("--context", raw)?),
                None => None,
            };

            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!("{}/v1/workspaces/{ws_id}/triggers", cfg.base_url);

            let mut body = Map::new();
            body.insert("kind".to_owned(), Value::String(resolved_kind.as_str().to_owned()));
            body.insert("machine".to_owned(), Value::String(safe_machine));
            if let Some(ev) = event {
                body.insert("event".to_owned(), Value::String(ev));
            }
            if let Some(p) = preset {
                body.insert("preset".to_owned(), Value::String(p));
            }
            if let Some(c) = cron {
                body.insert("cron_expr".to_owned(), Value::String(c));
            }
            if let Some(tz) = timezone {
                body.insert("timezone".to_owned(), Value::String(tz));
            }
            if let Some(ctx) = initial_context {
                body.insert("initial_context".to_owned(), ctx);
            }

            let payload = send_json_request(
                client
                    .post(&url)
                    .bearer_auth(cfg.token.expose_secret())
                    .json(&Value::Object(body)),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            let id = enveloped
                .get("trigger_id")
                .or_else(|| enveloped.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("-");
            println!("Created {} trigger `{id}` in workspace {ws_id}.", resolved_kind.as_str());
            if let Some(webhook_url) = enveloped.get("webhook_url").and_then(Value::as_str) {
                println!("Webhook URL: {webhook_url}");
            }
            Ok(())
        }
        CloudTriggersCommand::Delete {
            trigger_id,
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let safe_id = validate_path_segment("trigger_id", &trigger_id)?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!("{}/v1/workspaces/{ws_id}/triggers/{safe_id}", cfg.base_url);
            let payload = send_json_request(
                client
                    .delete(&url)
                    .bearer_auth(cfg.token.expose_secret()),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            println!("Deleted trigger `{safe_id}` from workspace {ws_id}.");
            Ok(())
        }
    }
}

async fn exec_domains(action: CloudDomainsCommand) -> Result<(), CloudError> {
    match action {
        CloudDomainsCommand::List {
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!("{}/v1/workspaces/{ws_id}/domains", cfg.base_url);
            let payload = send_json_request(
                client
                    .get(&url)
                    .bearer_auth(cfg.token.expose_secret()),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            let domains = enveloped
                .get("domains")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if domains.is_empty() {
                println!("No custom domains attached to workspace {ws_id}.");
            } else {
                for item in &domains {
                    let host = item.get("hostname").and_then(Value::as_str).unwrap_or("-");
                    let status = item.get("status").and_then(Value::as_str).unwrap_or("-");
                    println!("  {host:<40}  {status}");
                }
            }
            Ok(())
        }
        CloudDomainsCommand::Add {
            hostname,
            machine,
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let safe_host = validate_path_segment("hostname", &hostname)?;
            let safe_machine = match machine.as_deref() {
                Some(m) => Some(validate_path_segment("machine", m)?),
                None => None,
            };
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!("{}/v1/workspaces/{ws_id}/domains", cfg.base_url);
            let mut body = Map::new();
            body.insert("hostname".to_owned(), Value::String(safe_host.clone()));
            if let Some(m) = safe_machine {
                body.insert("machine".to_owned(), Value::String(m));
            }
            let payload = send_json_request(
                client
                    .post(&url)
                    .bearer_auth(cfg.token.expose_secret())
                    .json(&Value::Object(body)),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            let status = enveloped
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            println!("Added domain `{safe_host}` to workspace {ws_id} (status: {status}).");
            Ok(())
        }
        CloudDomainsCommand::Verify {
            hostname,
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let safe_host = validate_path_segment("hostname", &hostname)?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!(
                "{}/v1/workspaces/{ws_id}/domains/{safe_host}/verify",
                cfg.base_url
            );
            let payload = send_json_request(
                client
                    .post(&url)
                    .bearer_auth(cfg.token.expose_secret()),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            let verified = enveloped
                .get("verified")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = enveloped
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or(if verified { "verified" } else { "pending" });
            println!("Domain `{safe_host}` verification status: {status}");
            Ok(())
        }
        CloudDomainsCommand::Delete {
            hostname,
            workspace,
            cloud_url,
            json,
        } => {
            let cfg = resolve_cloud_config(cloud_url.as_deref(), json)?;
            let safe_host = validate_path_segment("hostname", &hostname)?;
            let client = build_http_client(Some(Duration::from_secs(30)))?;
            let ws_id =
                resolve_workspace_id(&client, &cfg, workspace.as_deref(), None, false).await?;
            let url = format!(
                "{}/v1/workspaces/{ws_id}/domains/{safe_host}",
                cfg.base_url
            );
            let payload = send_json_request(
                client
                    .delete(&url)
                    .bearer_auth(cfg.token.expose_secret()),
            )
            .await?;
            let enveloped = ensure_headless_envelope(payload);
            if json {
                return print_json_stdout(&enveloped);
            }
            println!("Removed domain `{safe_host}` from workspace {ws_id}.");
            Ok(())
        }
    }
}

fn map_remote_exit_code(remote_exit: i64) -> u8 {
    if remote_exit == 0 {
        0
    } else if remote_exit < 0 {
        1
    } else {
        u8::try_from(remote_exit.min(255)).unwrap_or(1)
    }
}

async fn exec_workspace_cmd(args: CloudExecArgs) -> Result<ExitCode, CloudError> {
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), args.json)?;
    let client = build_http_client(Some(Duration::from_secs(120)))?;
    let ws_id = resolve_workspace_id(&client, &cfg, args.workspace.as_deref(), None, false).await?;
    let url = format!("{}/v1/workspaces/{ws_id}/exec", cfg.base_url);
    let payload = send_json_request(
        client
            .post(&url)
            .bearer_auth(cfg.token.expose_secret())
            .json(&json!({ "cmd": args.cmd })),
    )
    .await?;

    let remote_exit = payload
        .get("exit_code")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let exit_u8 = map_remote_exit_code(remote_exit);

    if args.json {
        let mut enveloped = ensure_headless_envelope(payload);
        if let Some(obj) = enveloped.as_object_mut() {
            obj.insert("ok".to_owned(), Value::Bool(remote_exit == 0));
            obj.entry("exit_code".to_owned())
                .or_insert_with(|| json!(remote_exit));
            obj.entry("workspace_id".to_owned())
                .or_insert_with(|| Value::String(ws_id));
        }
        print_json_stdout(&enveloped)?;
        return Ok(ExitCode::from(exit_u8));
    }

    if let Some(out) = payload.get("stdout").and_then(Value::as_str)
        && !out.is_empty()
    {
        print!("{out}");
        let _ = std::io::stdout().flush();
    }
    if let Some(err) = payload.get("stderr").and_then(Value::as_str)
        && !err.is_empty()
    {
        eprint!("{err}");
        let _ = std::io::stderr().flush();
    }
    Ok(ExitCode::from(exit_u8))
}

/// Serializes a structured PTY window resize frame sent over the `/console` WebSocket.
///
/// Using a JSON text frame keeps out-of-band terminal geometry updates distinct from binary
/// stdin/stdout byte streams so `SIGWINCH` resizes cannot collide with raw terminal escapes.
pub fn serialize_resize_frame(cols: u16, rows: u16) -> String {
    json!({
        "type": "resize",
        "cols": cols,
        "rows": rows,
    })
    .to_string()
}

fn ws_console_url(base_url: &str, ws_id: &str) -> Result<String, CloudError> {
    let trimmed = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("wss://") || trimmed.starts_with("ws://") {
        trimmed.to_owned()
    } else {
        return Err(CloudError::InvalidInput {
            code: "invalid_cloud_url",
            message: format!("unsupported cloud URL scheme `{base_url}`"),
        });
    };
    Ok(format!("{ws_base}/v1/workspaces/{ws_id}/console"))
}

/// RAII guard that enables terminal raw mode for interactive PTY sessions and unconditionally
/// restores cooked mode on normal exit, error, panic unwind, or `SIGINT`.
struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enter_if_tty(is_tty: bool) -> Result<Self, CloudError> {
        if !is_tty {
            return Ok(Self { active: false });
        }
        crossterm::terminal::enable_raw_mode().map_err(|e| CloudError::Transport {
            message: format!("failed to enable terminal raw mode: {e}"),
        })?;
        Ok(Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

/// Cancellable `AsyncRead` wrapper over process stdin for interactive console sessions.
///
/// Using `tokio::io::stdin()` spawns a blocking task on Tokio's blocking pool that cannot be
/// interrupted when the WebSocket closes, causing `Runtime::drop` to hang until the user presses
/// a key. On Unix, this reader uses a dedicated `std::thread` with `libc::poll` over
/// `[STDIN_FILENO, wake_pipe_read_fd]` so stdin file flags (e.g. `O_NONBLOCK`) are never mutated
/// and dropping the reader wakes and joins the thread immediately.
struct ConsoleStdinReader {
    rx: mpsc::UnboundedReceiver<std::io::Result<Vec<u8>>>,
    pending: Vec<u8>,
    pending_pos: usize,
    #[cfg(unix)]
    wake_write_fd: libc::c_int,
    #[cfg(unix)]
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ConsoleStdinReader {
    fn spawn() -> Result<Self, CloudError> {
        let (tx, rx) = mpsc::unbounded_channel();

        #[cfg(unix)]
        {
            let mut pipe_fds = [0 as libc::c_int; 2];
            // SAFETY: `pipe_fds` is a valid 2-element array for `libc::pipe`.
            if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
                return Err(CloudError::Transport {
                    message: format!(
                        "failed creating console stdin wake pipe: {}",
                        std::io::Error::last_os_error()
                    ),
                });
            }
            let wake_read_fd = pipe_fds[0];
            let wake_write_fd = pipe_fds[1];
            // SAFETY: setting `FD_CLOEXEC` on newly created pipe descriptors.
            unsafe {
                let _ = libc::fcntl(wake_read_fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let _ = libc::fcntl(wake_write_fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }

            let handle = std::thread::Builder::new()
                .name("starness-console-stdin".to_owned())
                .spawn(move || {
                    let mut buf = [0_u8; 4096];
                    loop {
                        let mut pfds = [
                            libc::pollfd {
                                fd: libc::STDIN_FILENO,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                            libc::pollfd {
                                fd: wake_read_fd,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                        ];
                        // SAFETY: `pfds` points to 2 valid `pollfd` entries.
                        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                        if rc < 0 {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            let _ = tx.send(Err(err));
                            break;
                        }
                        if pfds[1].revents != 0 {
                            break;
                        }
                        if (pfds[0].revents & libc::POLLNVAL) != 0 {
                            break;
                        }
                        if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                            // SAFETY: reading into `buf` from `STDIN_FILENO`.
                            let n = unsafe {
                                libc::read(
                                    libc::STDIN_FILENO,
                                    buf.as_mut_ptr().cast::<libc::c_void>(),
                                    buf.len(),
                                )
                            };
                            if n > 0 {
                                #[allow(clippy::cast_sign_loss)]
                                if tx.send(Ok(buf[..n as usize].to_vec())).is_err() {
                                    break;
                                }
                            } else if n == 0 {
                                break;
                            } else {
                                let err = std::io::Error::last_os_error();
                                if err.kind() == std::io::ErrorKind::Interrupted {
                                    continue;
                                }
                                let _ = tx.send(Err(err));
                                break;
                            }
                        }
                    }
                    // SAFETY: thread uniquely owns `wake_read_fd`.
                    unsafe {
                        let _ = libc::close(wake_read_fd);
                    }
                })
                .map_err(|e| {
                    // SAFETY: cleaning up both pipe fds when thread spawn fails.
                    unsafe {
                        let _ = libc::close(wake_read_fd);
                        let _ = libc::close(wake_write_fd);
                    }
                    CloudError::Transport {
                        message: format!("failed spawning console stdin reader thread: {e}"),
                    }
                })?;

            Ok(Self {
                rx,
                pending: Vec::new(),
                pending_pos: 0,
                wake_write_fd,
                handle: Some(handle),
            })
        }

        #[cfg(not(unix))]
        {
            let _ = std::thread::Builder::new()
                .name("starness-console-stdin".to_owned())
                .spawn(move || {
                    let mut stdin = std::io::stdin();
                    let mut buf = [0_u8; 4096];
                    loop {
                        match stdin.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if tx.send(Ok(buf[..n].to_vec())).is_err() {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                break;
                            }
                        }
                    }
                })
                .map_err(|e| CloudError::Transport {
                    message: format!("failed spawning console stdin reader thread: {e}"),
                })?;
            Ok(Self {
                rx,
                pending: Vec::new(),
                pending_pos: 0,
            })
        }
    }
}

#[cfg(unix)]
impl Drop for ConsoleStdinReader {
    fn drop(&mut self) {
        let byte = [1_u8];
        // SAFETY: waking and closing the write end of our private wake pipe.
        unsafe {
            let _ = libc::write(self.wake_write_fd, byte.as_ptr().cast::<libc::c_void>(), 1);
            let _ = libc::close(self.wake_write_fd);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl AsyncRead for ConsoleStdinReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.pending_pos < this.pending.len() {
            let avail = &this.pending[this.pending_pos..];
            let to_copy = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..to_copy]);
            this.pending_pos += to_copy;
            if this.pending_pos >= this.pending.len() {
                this.pending.clear();
                this.pending_pos = 0;
            }
            return std::task::Poll::Ready(Ok(()));
        }

        match this.rx.poll_recv(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(None) => std::task::Poll::Ready(Ok(())),
            std::task::Poll::Ready(Some(Err(e))) => std::task::Poll::Ready(Err(e)),
            std::task::Poll::Ready(Some(Ok(chunk))) => {
                let to_copy = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk[..to_copy]);
                if to_copy < chunk.len() {
                    this.pending = chunk;
                    this.pending_pos = to_copy;
                }
                std::task::Poll::Ready(Ok(()))
            }
        }
    }
}

async fn run_console_ws_session<S, R, W>(
    ws_stream: S,
    mut input: R,
    mut output: W,
    mut resize_rx: mpsc::UnboundedReceiver<(u16, u16)>,
    initial_size: Option<(u16, u16)>,
) -> Result<(), CloudError>
where
    S: futures::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>>
        + futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    if let Some((cols, rows)) = initial_size {
        ws_tx
            .send(WsMessage::Text(serialize_resize_frame(cols, rows).into()))
            .await
            .map_err(|e| CloudError::Transport {
                message: format!("failed sending initial PTY resize frame: {e}"),
            })?;
    }

    let mut stdin_buf = [0_u8; 4096];
    let mut stdin_open = true;

    loop {
        tokio::select! {
            ws_item = ws_rx.next() => {
                match ws_item {
                    Some(Ok(WsMessage::Binary(data))) => {
                        output.write_all(&data).await.map_err(|e| CloudError::Transport {
                            message: format!("failed writing console output: {e}"),
                        })?;
                        output.flush().await.map_err(|e| CloudError::Transport {
                            message: format!("failed flushing console output: {e}"),
                        })?;
                    }
                    Some(Ok(WsMessage::Text(text))) => {
                        output.write_all(text.as_bytes()).await.map_err(|e| CloudError::Transport {
                            message: format!("failed writing console output: {e}"),
                        })?;
                        output.flush().await.map_err(|e| CloudError::Transport {
                            message: format!("failed flushing console output: {e}"),
                        })?;
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        let _ = ws_tx.send(WsMessage::Pong(payload)).await;
                    }
                    Some(Ok(WsMessage::Pong(_) | WsMessage::Frame(_))) => {}
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    Some(Err(e)) => {
                        return Err(CloudError::Transport {
                            message: format!("console WebSocket error: {e}"),
                        });
                    }
                }
            }
            read_res = input.read(&mut stdin_buf), if stdin_open => {
                match read_res {
                    Ok(0) => {
                        stdin_open = false;
                        // In non-interactive piped mode, half-closing stdin does not tear down
                        // the socket immediately so remaining server output can drain cleanly.
                    }
                    Ok(n) => {
                        ws_tx
                            .send(WsMessage::Binary(stdin_buf[..n].to_vec().into()))
                            .await
                            .map_err(|e| CloudError::Transport {
                                message: format!("failed sending console input: {e}"),
                            })?;
                    }
                    Err(e) => {
                        return Err(CloudError::Transport {
                            message: format!("failed reading console input: {e}"),
                        });
                    }
                }
            }
            maybe_size = resize_rx.recv() => {
                if let Some((cols, rows)) = maybe_size {
                    ws_tx
                        .send(WsMessage::Text(serialize_resize_frame(cols, rows).into()))
                        .await
                        .map_err(|e| CloudError::Transport {
                            message: format!("failed sending PTY resize frame: {e}"),
                        })?;
                }
            }
            // Keep `ctrl_c()` active even in raw mode: keyboard Ctrl-C sends raw byte `0x03`
            // on stdin (forwarded to the remote PTY), whereas an external OS `SIGINT` must
            // cleanly exit and drop `RawModeGuard` to restore cooked terminal mode.
            _ = tokio::signal::ctrl_c() => {
                let _ = tokio::time::timeout(
                    Duration::from_millis(200),
                    ws_tx.send(WsMessage::Close(None)),
                )
                .await;
                return Err(CloudError::Interrupted);
            }
        }
    }

    let _ = tokio::time::timeout(
        Duration::from_millis(200),
        ws_tx.send(WsMessage::Close(None)),
    )
    .await;
    Ok(())
}

async fn exec_console(args: ConsoleArgs) -> Result<(), CloudError> {
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), false)?;
    let client = build_http_client(Some(Duration::from_secs(30)))?;
    let ws_id = resolve_workspace_id(&client, &cfg, args.workspace.as_deref(), None, false).await?;
    let url = ws_console_url(&cfg.base_url, &ws_id)?;

    let mut req = url
        .as_str()
        .into_client_request()
        .map_err(|e| CloudError::InvalidInput {
            code: "invalid_console_url",
            message: format!("failed building console WebSocket request: {e}"),
        })?;
    let auth_val = HeaderValue::from_str(&format!("Bearer {}", cfg.token.expose_secret()))
        .map_err(|e| CloudError::InvalidInput {
            code: "invalid_token",
            message: format!("invalid authorization header value: {e}"),
        })?;
    req.headers_mut().insert(AUTHORIZATION, auth_val);

    let (ws_stream, _) = tokio::select! {
        res = connect_async(req) => res.map_err(|e| CloudError::Transport {
            message: format!("failed connecting to workspace console: {e}"),
        })?,
        _ = tokio::signal::ctrl_c() => return Err(CloudError::Interrupted),
    };

    let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let _raw_guard = RawModeGuard::enter_if_tty(is_tty)?;
    let initial_size = if is_tty {
        crossterm::terminal::size().ok()
    } else {
        None
    };

    let (resize_tx, resize_rx) = mpsc::unbounded_channel();

    #[cfg(unix)]
    let _sigwinch_task = if is_tty {
        let tx = resize_tx.clone();
        Some(tokio::spawn(async move {
            if let Ok(mut stream) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
            {
                while stream.recv().await.is_some() {
                    if let Ok((cols, rows)) = crossterm::terminal::size()
                        && tx.send((cols, rows)).is_err()
                    {
                        break;
                    }
                }
            }
        }))
    } else {
        None
    };

    let stdin_reader = ConsoleStdinReader::spawn()?;
    let result = run_console_ws_session(
        ws_stream,
        stdin_reader,
        tokio::io::stdout(),
        resize_rx,
        initial_size,
    )
    .await;

    #[cfg(unix)]
    if let Some(handle) = _sigwinch_task {
        handle.abort();
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn temp_bundle_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "starness-cloud-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cloud_config_debug_redacts_secret_token() {
        let cfg = CloudConfig {
            base_url: "https://api.starness.cloud".to_owned(),
            token: SecretString::from("st_pat_super_secret_token_value_12345".to_owned()),
        };
        let rendered = format!("{cfg:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains("st_pat_super_secret_token_value_12345"));
    }

    #[test]
    fn package_star_bundle_discovers_transitive_loads_ui_json_and_cycles() {
        let root = temp_bundle_dir("transitive");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(
            root.join("main.star"),
            r#"load("@starness/llm", "invoke_llm")
load("lib/a.star", "A")
x = A
"#,
        )
        .unwrap();
        fs::write(root.join("main.ui.json"), r#"{"views": []}"#).unwrap();
        fs::write(
            root.join("lib/a.star"),
            r#"load("b.star", "B")
A = B
"#,
        )
        .unwrap();
        fs::write(
            root.join("lib/b.star"),
            r#"load("a.star", "A")
B = 1
"#,
        )
        .unwrap();

        let bundle = package_star_bundle(&root.join("main.star")).unwrap();
        assert_eq!(bundle.entry_file, "main.star");
        assert!(bundle.files.contains_key("main.star"));
        assert!(bundle.files.contains_key("main.ui.json"));
        assert!(bundle.files.contains_key("lib/a.star"));
        assert!(bundle.files.contains_key("lib/b.star"));
        assert_eq!(bundle.files.len(), 4);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn package_star_bundle_rejects_path_traversal_and_absolute_loads() {
        let outer = temp_bundle_dir("traversal");
        let inner = outer.join("proj");
        fs::create_dir_all(&inner).unwrap();
        fs::write(outer.join("secret.star"), "SECRET = 1\n").unwrap();
        fs::write(
            inner.join("entry.star"),
            r#"load("../secret.star", "SECRET")
x = SECRET
"#,
        )
        .unwrap();

        let err = package_star_bundle(&inner.join("entry.star")).unwrap_err();
        assert_eq!(err.code(), "path_traversal");

        fs::write(
            inner.join("abs.star"),
            r#"load("/etc/passwd", "X")
x = X
"#,
        )
        .unwrap();
        let abs_err = package_star_bundle(&inner.join("abs.star")).unwrap_err();
        assert_eq!(abs_err.code(), "invalid_load_path");

        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn package_10_file_bundle_completes_under_25ms() {
        let root = temp_bundle_dir("perf10");
        fs::create_dir_all(root.join("mods")).unwrap();
        let mut entry_src = String::from("load(\"@starness/llm\", \"invoke_llm\")\n");
        for i in 1..=9 {
            entry_src.push_str(&format!("load(\"mods/m{i}.star\", \"V{i}\")\n"));
            let body = if i < 9 {
                format!("load(\"m{}.star\", \"V{}\")\nV{i} = {}\n", i + 1, i + 1, i)
            } else {
                format!("V{i} = {i}\n")
            };
            fs::write(root.join(format!("mods/m{i}.star")), body).unwrap();
        }
        entry_src.push_str("TOTAL = V1\n");
        fs::write(root.join("entry.star"), entry_src).unwrap();

        let entry = root.join("entry.star");
        let _ = package_star_bundle(&entry).unwrap();

        let mut samples = Vec::with_capacity(10);
        for _ in 0..10 {
            let t0 = Instant::now();
            let bundle = package_star_bundle(&entry).unwrap();
            let elapsed = t0.elapsed();
            assert_eq!(bundle.files.len(), 10);
            samples.push(elapsed.as_secs_f64() * 1000.0);
        }
        samples.sort_by(|a, b| a.total_cmp(b));
        let median_ms = samples[samples.len() / 2];
        assert!(
            median_ms <= 25.0,
            "10-file bundle packaging median {median_ms:.2} ms exceeded 25 ms gate"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sse_decoder_handles_crlf_lf_and_partial_chunks() {
        let mut dec = SseDecoder::default();
        let frames = dec.push(b"id: 1\ndata: {\"seq\":1}\n\nid: 2\r\ndata: {\"seq\":2}\r\n\r\ndata: {\"par");
        assert_eq!(frames, vec![r#"{"seq":1}"#, r#"{"seq":2}"#]);
        let rest = dec.push(b"tial\":3}\n\n");
        assert_eq!(rest, vec![r#"{"partial":3}"#]);
        assert!(dec.raw_buf.is_empty());
        assert!(dec.pending_data.is_empty());
    }

    #[test]
    fn sse_decoder_preserves_multibyte_utf8_emoji_split_across_chunks() {
        let full = "data: {\"msg\":\"hello 🚀 world\"}\n\n".as_bytes();
        let emoji_start = full
            .windows(4)
            .position(|w| w == "🚀".as_bytes())
            .expect("emoji bytes present");
        let split_at = emoji_start + 2;

        let mut dec = SseDecoder::default();
        assert!(dec.push(&full[..split_at]).is_empty());
        let frames = dec.push(&full[split_at..]);
        assert_eq!(frames, vec![r#"{"msg":"hello 🚀 world"}"#]);
        assert!(!frames[0].contains('\u{FFFD}'));
    }

    #[derive(Default)]
    struct InMemoryTokenStore {
        token: std::sync::Mutex<Option<SecretString>>,
    }

    impl TokenStore for InMemoryTokenStore {
        fn get(&self) -> Result<Option<SecretString>, CloudError> {
            Ok(self.token.lock().unwrap().clone())
        }

        fn set(&self, token: &SecretString) -> Result<(), CloudError> {
            *self.token.lock().unwrap() = Some(token.clone());
            Ok(())
        }

        fn delete(&self) -> Result<bool, CloudError> {
            Ok(self.token.lock().unwrap().take().is_some())
        }
    }

    #[test]
    fn serialize_resize_frame_emits_structured_json() {
        let frame = serialize_resize_frame(132, 43);
        let parsed: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(parsed["type"], "resize");
        assert_eq!(parsed["cols"], 132);
        assert_eq!(parsed["rows"], 43);
    }

    #[test]
    fn ws_console_url_maps_http_and_https_schemes() {
        assert_eq!(
            ws_console_url("https://api.starness.cloud/", "ws_123").unwrap(),
            "wss://api.starness.cloud/v1/workspaces/ws_123/console"
        );
        assert_eq!(
            ws_console_url("http://127.0.0.1:8080", "ws_abc").unwrap(),
            "ws://127.0.0.1:8080/v1/workspaces/ws_abc/console"
        );
        assert_eq!(
            ws_console_url("ftp://example.com", "ws_abc")
                .unwrap_err()
                .code(),
            "invalid_cloud_url"
        );
    }

    #[test]
    fn is_safe_browser_url_allows_only_http_and_https() {
        assert!(is_safe_browser_url("https://starness.cloud/device?code=ABCD"));
        assert!(is_safe_browser_url("http://127.0.0.1:8080/device"));
        assert!(!is_safe_browser_url("file:///etc/passwd"));
        assert!(!is_safe_browser_url("javascript:alert(1)"));
        assert!(!is_safe_browser_url("data:text/html,<script>alert(1)</script>"));
        assert!(!is_safe_browser_url("ftp://example.com/file"));
        assert!(!is_safe_browser_url(""));
    }

    #[test]
    fn map_remote_exit_code_never_clamps_negative_to_zero() {
        assert_eq!(map_remote_exit_code(0), 0);
        assert_eq!(map_remote_exit_code(-1), 1);
        assert_eq!(map_remote_exit_code(-137), 1);
        assert_eq!(map_remote_exit_code(42), 42);
        assert_eq!(map_remote_exit_code(300), 255);
    }

    #[test]
    fn scrub_secret_from_error_redacts_echoed_secret_bytes() {
        let raw_secret = "sk_live_super_secret_echo_99999";
        let err = CloudError::Api {
            status: 500,
            code: "server_error".to_owned(),
            message: format!("proxy echoed body containing {raw_secret} twice: {raw_secret}"),
        };
        let scrubbed = scrub_secret_from_error(err, raw_secret);
        let msg = scrubbed.message();
        assert!(!msg.contains(raw_secret), "secret leaked in message: {msg}");
        assert_eq!(
            msg,
            "proxy echoed body containing [REDACTED] twice: [REDACTED]"
        );
    }

    #[tokio::test]
    async fn login_resolve_logout_with_store_round_trip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 4096];
                let _ = stream.read(&mut buf).await.unwrap();
                let body = if idx == 0 {
                    json!({
                        "device_code": "dev_unit_1",
                        "user_code": "UNIT-1234",
                        "verification_uri": format!("http://{addr}/device"),
                        "expires_in": 60,
                        "interval_ms": 1,
                    })
                } else {
                    json!({
                        "access_token": "st_pat_behavioral_store_token_777",
                        "org": { "slug": "acme" }
                    })
                };
                let bytes = serde_json::to_vec(&body).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
                stream.flush().await.unwrap();
            }
        });

        let store = InMemoryTokenStore::default();
        let base_url = format!("http://{addr}");
        exec_login_with_store(
            LoginArgs {
                no_browser: true,
                status: false,
                cloud_url: Some(base_url.clone()),
                json: false,
            },
            &store,
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert_eq!(
            store.get().unwrap().unwrap().expose_secret(),
            "st_pat_behavioral_store_token_777"
        );

        let env_token_unset = std::env::var(ENV_CLOUD_TOKEN)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .is_none();
        if env_token_unset {
            let (cfg, src) =
                resolve_cloud_config_with_store(Some(&base_url), true, &store).unwrap();
            assert_eq!(src, TokenSource::Keyring);
            assert_eq!(
                cfg.token.expose_secret(),
                "st_pat_behavioral_store_token_777"
            );
        }

        exec_logout_with_store(LogoutArgs { json: false }, &store).unwrap();
        assert!(store.get().unwrap().is_none());

        if env_token_unset {
            let err = resolve_cloud_config_with_store(Some(&base_url), true, &store).unwrap_err();
            assert_eq!(err.code(), "auth_required");
        }
    }

    #[tokio::test]
    async fn console_ws_session_forwards_pty_io_and_resize_frames() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut received_resizes = Vec::new();
            let mut received_input = Vec::new();

            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    WsMessage::Text(txt) => {
                        let parsed: Value = serde_json::from_str(&txt).unwrap();
                        if parsed["type"] == "resize" {
                            received_resizes.push((
                                parsed["cols"].as_u64().unwrap(),
                                parsed["rows"].as_u64().unwrap(),
                            ));
                            if received_resizes.len() == 2 {
                                ws.send(WsMessage::Binary(b"resized-ok\n".to_vec().into()))
                                    .await
                                    .unwrap();
                                ws.send(WsMessage::Close(None)).await.unwrap();
                                break;
                            }
                        }
                    }
                    WsMessage::Binary(bytes) => {
                        received_input.extend_from_slice(&bytes);
                        ws.send(WsMessage::Binary(
                            format!("echo:{}", String::from_utf8_lossy(&bytes))
                                .into_bytes()
                                .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    WsMessage::Close(_) => break,
                    _ => {}
                }
            }
            (received_resizes, received_input)
        });

        let (ws_stream, _) = connect_async(format!("ws://{addr}")).await.unwrap();
        let (mut stdin_writer, stdin_reader) = tokio::io::duplex(256);
        let (stdout_writer, mut stdout_reader) = tokio::io::duplex(256);
        let (resize_tx, resize_rx) = mpsc::unbounded_channel();

        let driver = tokio::spawn(async move {
            stdin_writer.write_all(b"id -un\n").await.unwrap();
            stdin_writer.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            resize_tx.send((120, 40)).unwrap();
            drop(stdin_writer);
            drop(resize_tx);
        });

        run_console_ws_session(
            ws_stream,
            stdin_reader,
            stdout_writer,
            resize_rx,
            Some((80, 24)),
        )
        .await
        .unwrap();

        driver.await.unwrap();
        let (resizes, input) = server_task.await.unwrap();
        assert_eq!(resizes, vec![(80, 24), (120, 40)]);
        assert_eq!(String::from_utf8_lossy(&input), "id -un\n");

        let mut captured = Vec::new();
        stdout_reader.read_to_end(&mut captured).await.unwrap();
        let out_str = String::from_utf8_lossy(&captured);
        assert!(out_str.contains("echo:id -un\n"), "stdout was: {out_str:?}");
        assert!(out_str.contains("resized-ok\n"), "stdout was: {out_str:?}");
    }

    #[test]
    fn derive_project_slug_uses_sanitized_filename_or_starness_toml() {
        assert_eq!(
            derive_project_slug(Path::new("examples/ui_showcase.star")),
            "ui-showcase"
        );
        assert_eq!(
            derive_project_slug(Path::new("/tmp/My__Agent!!2026.star")),
            "my-agent-2026"
        );
        let dir = std::env::temp_dir().join(format!("starness_proj_toml_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("starness.toml"), "[project]\nname = \"Acme Support\"\n").unwrap();
        assert_eq!(derive_project_slug(&dir.join("main.star")), "acme-support");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_matches_until_respects_waiting_final_and_named_states() {
        let waiting = json!({"status": "waiting", "active_states": ["flow.review"]});
        let active = json!({"status": "active", "active_states": ["flow.draft"]});
        let done = json!({"status": "completed", "done": true, "active_states": ["flow.done"]});

        assert!(snapshot_matches_until(&waiting, "waiting"));
        assert!(!snapshot_matches_until(&waiting, "final"));
        assert!(snapshot_matches_until(&waiting, "review"));
        assert!(!snapshot_matches_until(&active, "waiting"));
        assert!(snapshot_matches_until(&active, "draft"));
        assert!(snapshot_matches_until(&done, "waiting"));
        assert!(snapshot_matches_until(&done, "final"));
        assert!(snapshot_matches_until(&done, "review"));
    }

    #[test]
    fn flattened_trace_records_decode_milestones_and_log_lines_accurately() {
        let tr = json!({
            "seq": 2,
            "t_ms": 15,
            "machine": "flow",
            "kind": "transition",
            "event": { "type": "APPROVE", "payload": null, "origin": "external" },
            "from": ["review"],
            "to": ["done"]
        });
        let (m_val, m_line) = milestone_from_trace_record(&tr).expect("transition milestone");
        assert_eq!(m_val["kind"], "transition");
        assert_eq!(m_val["event"], "APPROVE");
        assert!(m_line.contains("APPROVE"), "line: {m_line}");

        let log_line = format_trace_record_line(&tr);
        assert!(log_line.starts_with("#2 transition "), "log: {log_line}");

        let svc = json!({
            "seq": 3,
            "kind": "service_started",
            "state": "draft",
            "src": "@starness/llm"
        });
        let (svc_val, svc_line) = milestone_from_trace_record(&svc).expect("service milestone");
        assert_eq!(svc_val["kind"], "invoking");
        assert_eq!(svc_val["service"], "@starness/llm");
        assert!(svc_line.contains("@starness/llm"));

        let snap = json!({
            "status": "waiting",
            "accepted_events": [
                {
                    "name": "APPROVE",
                    "payload_schema": {
                        "type": "object",
                        "properties": { "note": { "type": "string" } },
                        "required": ["note"]
                    }
                }
            ]
        });
        let cmds = build_next_commands("flow", "inst-1", &snap);
        assert!(cmds[0].contains("--payload '{\"note\":\"<note>\"}'"), "cmds: {cmds:?}");
    }
}
