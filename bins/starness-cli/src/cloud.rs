use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::time::Duration;

use clap::{Args, Subcommand};
use reqwest::StatusCode;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use starlark::syntax::AstModule;
use starness_runtime::HEADLESS_SCHEMA_VERSION;
use starness_starlark::{chart_dialect, resolve_builtin_module};

use crate::HUMAN_TO_STDERR;

pub const DEFAULT_CLOUD_URL: &str = "https://api.starness.cloud";
pub const ENV_CLOUD_TOKEN: &str = "STARNESS_CLOUD_TOKEN";
pub const ENV_CLOUD_URL: &str = "STARNESS_CLOUD_URL";

#[derive(Debug, Subcommand)]
pub enum CloudCommand {
    /// Show authenticated organization, managed credit wallet balance, and workspaces.
    Status(StatusArgs),

    /// Bundle a local `.star` workflow (transitive `load(...)` files and sibling `.ui.json`) and deploy it to Starness Cloud.
    Deploy(DeployArgs),

    /// Start a workflow instance on Starness Cloud (optionally waiting for completion and usage).
    Run(CloudRunArgs),

    /// Fetch paged JSONL trace logs or stream live SSE trace events for a cloud workflow instance.
    Logs(CloudLogsArgs),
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

    /// Target workspace ID (`ws_...`) or slug.
    #[arg(long, value_name = "WORKSPACE")]
    pub workspace: Option<String>,

    /// Create (or reuse) a workspace with this slug before deploying.
    #[arg(long = "create-workspace", value_name = "SLUG")]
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
    /// Deployed workflow machine ID.
    pub machine: String,

    /// Target workspace ID (`ws_...`) or slug.
    #[arg(long, value_name = "WORKSPACE")]
    pub workspace: Option<String>,

    /// JSON object passed as workflow `input` (mutually exclusive with `--context`).
    #[arg(long, value_name = "JSON")]
    pub input: Option<String>,

    /// JSON object merged into initial workflow `context` (mutually exclusive with `--input`).
    #[arg(long, value_name = "JSON")]
    pub context: Option<String>,

    /// Explicit instance ID to assign (used with `--idempotent` for safe retries).
    #[arg(long, value_name = "ID")]
    pub id: Option<String>,

    /// Return the existing instance if `--id` already exists instead of failing with conflict.
    #[arg(long)]
    pub idempotent: bool,

    /// Wait for the instance to reach a settled state and return final snapshot plus `usage`.
    #[arg(long)]
    pub wait: bool,

    /// Maximum wait duration in milliseconds when `--wait` is set.
    #[arg(long = "timeout-ms", value_name = "MS")]
    pub timeout_ms: Option<u64>,

    /// Override the Starness Cloud Control Plane API base URL (`STARNESS_CLOUD_URL`).
    #[arg(long = "cloud-url", value_name = "URL")]
    pub cloud_url: Option<String>,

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

    /// Target workspace ID (`ws_...`) or slug.
    #[arg(long, value_name = "WORKSPACE")]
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
        CloudCommand::Run(args) => run_with_runtime(args.json, exec_run(args)),
        CloudCommand::Logs(args) => run_with_runtime(args.json, exec_logs(args)),
    }
}

pub fn run_deploy(args: DeployArgs) -> ExitCode {
    run_with_runtime(args.json, exec_deploy(args))
}

fn run_with_runtime<F>(json_mode: bool, fut: F) -> ExitCode
where
    F: std::future::Future<Output = Result<(), CloudError>>,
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
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            emit_error(&err, json_mode);
            err.exit_code()
        }
    }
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
        println!("{}", Value::Object(obj));
    } else {
        eprintln!("ERROR [{}]: {}", err.code(), err.message());
    }
}

fn resolve_cloud_config(
    cloud_url_flag: Option<&str>,
    json_mode: bool,
) -> Result<CloudConfig, CloudError> {
    let base_url = cloud_url_flag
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
        .to_owned();

    let raw_token = std::env::var(ENV_CLOUD_TOKEN)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let Some(token_str) = raw_token else {
        let non_tty = json_mode || !std::io::stdin().is_terminal();
        let message = if non_tty {
            format!(
                "authentication required in non-interactive mode: set `{ENV_CLOUD_TOKEN}` (`st_pat_...`)"
            )
        } else {
            format!("not authenticated: export `{ENV_CLOUD_TOKEN}=st_pat_...` and retry")
        };
        return Err(CloudError::AuthRequired { message });
    };

    Ok(CloudConfig {
        base_url,
        token: SecretString::from(token_str),
    })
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
    let mut url = format!("{}/v1/workspaces", cfg.base_url);
    if let Some(slug) = slug_filter {
        let safe_slug = validate_path_segment("workspace slug", slug)?;
        url.push_str(&format!("?slug={safe_slug}"));
    }
    let payload = send_json_request(
        client
            .get(&url)
            .bearer_auth(cfg.token.expose_secret()),
    )
    .await?;
    Ok(payload
        .get("workspaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

async fn create_workspace(
    client: &reqwest::Client,
    cfg: &CloudConfig,
    slug: &str,
) -> Result<String, CloudError> {
    let safe_slug = validate_path_segment("workspace slug", slug)?;
    let url = format!("{}/v1/workspaces", cfg.base_url);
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
        .get("workspace_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| CloudError::Transport {
            message: "Control Plane create-workspace response missing `workspace_id`".to_owned(),
        })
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
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), args.json)?;
    let bundle = package_star_bundle(&args.file)?;
    let client = build_http_client(Some(Duration::from_secs(120)))?;
    let ws_id = resolve_workspace_id(
        &client,
        &cfg,
        args.workspace.as_deref(),
        args.create_workspace.as_deref(),
        true,
    )
    .await?;

    let url = format!("{}/v1/workspaces/{ws_id}/deployments", cfg.base_url);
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
    let machines: Vec<&str> = enveloped
        .get("machines")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    println!(
        "Deployed {} ({} file{}) -> workspace {} deployment {} v{} (reloaded_in_place={})",
        bundle.entry_file,
        bundle.files.len(),
        if bundle.files.len() == 1 { "" } else { "s" },
        ws_id,
        dep_id,
        version,
        reloaded
    );
    if !machines.is_empty() {
        println!("Machines: {}", machines.join(", "));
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

async fn exec_run(args: CloudRunArgs) -> Result<(), CloudError> {
    if args.input.is_some() && args.context.is_some() {
        return Err(CloudError::InvalidInput {
            code: "conflicting_arguments",
            message: "cannot pass both `--input` and `--context`".to_owned(),
        });
    }
    let cfg = resolve_cloud_config(args.cloud_url.as_deref(), args.json)?;
    let machine = validate_path_segment("machine", &args.machine)?;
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

    let timeout = if args.wait {
        let ms = args.timeout_ms.unwrap_or(60_000);
        Some(Duration::from_millis(ms.saturating_add(15_000)))
    } else {
        Some(Duration::from_secs(30))
    };
    let client = build_http_client(timeout)?;
    let ws_id = resolve_workspace_id(&client, &cfg, args.workspace.as_deref(), None, false).await?;

    let mut url = format!("{}/v1/workspaces/{ws_id}/machines/{machine}/instances", cfg.base_url);
    let mut query_parts = Vec::new();
    if args.wait {
        query_parts.push("wait=true".to_owned());
    }
    if let Some(ms) = args.timeout_ms {
        query_parts.push(format!("timeout_ms={ms}"));
    }
    if !query_parts.is_empty() {
        url.push('?');
        url.push_str(&query_parts.join("&"));
    }

    let mut body = Map::new();
    if let Some(id) = args.id {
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

    let payload = send_json_request(
        client
            .post(&url)
            .bearer_auth(cfg.token.expose_secret())
            .json(&Value::Object(body)),
    )
    .await?;
    let enveloped = ensure_headless_envelope(payload);

    if args.json {
        return print_json_stdout(&enveloped);
    }

    let inst_id = enveloped.get("id").and_then(Value::as_str).unwrap_or("-");
    let status = enveloped
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("-");
    println!("Instance : {inst_id}");
    println!("Machine  : {machine}");
    println!("Status   : {status}");
    if let Some(ctx) = enveloped.get("context") {
        println!("Context  : {ctx}");
    }
    if let Some(usage) = enveloped.get("usage") {
        println!("Usage    : {usage}");
    }
    Ok(())
}

fn format_trace_record_line(record: &Value) -> String {
    let seq = record
        .get("seq")
        .and_then(Value::as_u64)
        .map(|s| format!("#{s}"))
        .unwrap_or_else(|| "#?".to_owned());
    let kind = record
        .get("event")
        .and_then(|ev| {
            ev.as_str()
                .or_else(|| ev.as_object().and_then(|o| o.keys().next()).map(String::as_str))
        })
        .or_else(|| record.get("kind").and_then(Value::as_str))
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
            "{}/v1/workspaces/{ws_id}/machines/{machine}/instances/{instance_id}/trace?after={}&format=jsonl&follow=false",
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
        "{}/v1/workspaces/{ws_id}/machines/{machine}/instances/{instance_id}/trace?after={}&follow=true",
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
}
