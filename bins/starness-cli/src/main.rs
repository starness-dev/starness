mod cloud;
mod pull;
mod term;
mod tui;
mod tui_ratatui;

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use indexmap::IndexMap;
use serde_json::Value;
use starness_ir::{
    ActionDef, DiagnosticRenderOptions, IrDiagnostic, StateId, StateNodeDef,
    UiViewSheet, format_ir_diagnostics,
};
use starness_runtime::builtins::acp::serve_chart_as_acp_agent;
use starness_runtime::builtins::secrets::{
    SecretAvailability, check_required_secrets_with_gateway, check_secret_availability,
    is_ai_gateway_configured, preflight_check_chart_secrets,
};
use starness_runtime::{
    AtifExportMeta, CheckFileReport, CheckSuiteReport, EvalRunOptions, EvalSuiteReport,
    HEADLESS_SCHEMA_VERSION, HostCallbacks, McpServerOptions, ModelCatalogRow, ModelListFilter,
    PricingService, RunResult, ServeDefinition, ServeOptions, StarnessActor, StarnessSyncRunner,
    StructuredDiagnostic, TraceEvent, TraceReceiver, TraceRecord,
    active_states_have_autonomous_work, bind_serve_listener, compare_eval_reports,
    count_transitions, duration_ms_u64, render_mermaid, run_eval_suite, run_test_suite,
    serve_chart_as_mcp_stdio, serve_charts_http, trace_records_to_atif, validate_chart_models,
};
use starness_starlark::{
    BUILTIN_MODULES, ChartCompileError, CompiledArtifact, CompiledChart, builtin_module_globals,
    chart_dialect, chart_globals, compile_eval_suite_file, compile_starlark_artifact_file,
    compile_starlark_artifact_file_with_source, compile_starlark_file, compile_test_suite_file,
    inspect_compiled_chart, is_builtin_service, resolve_builtin_module,
};
use starlark::analysis::{EvalMessage, EvalSeverity};
use starlark::docs::DocModule;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::syntax::AstModule;
use starlark::typing::{AstModuleTypecheck, Interface, Ty};
use starlark_lsp::error::eval_message_to_lsp_diagnostic;
use starlark_lsp::server::{
    LspContext, LspEvalResult, LspUri, StringLiteralResult, stdio_server,
};
use starlark_syntax::codemap::{ResolvedPos, ResolvedSpan};
use term::{Paint, format_chart_check_details, format_elapsed};

#[derive(Debug, Parser)]
#[command(
    name = "starness",
    version,
    about = "Statically typechecked Starlark Harel statechart engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Parse, statically typecheck, evaluate, and validate `.star` statechart, test, and eval files.
    Check {
        /// One or more `.star` statechart, `@starness/test`, or `@starness/eval` files to validate.
        #[arg(required = true)]
        files: Vec<PathBuf>,

        /// Exported variable name holding the `StateChart`, `TestSuite`, or `EvalSuite` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// Optional external `*.ui.json` view-sheet file(s) or directory to validate against matching machines.
        #[arg(long = "ui", value_name = "PATH")]
        ui: Vec<PathBuf>,

        /// Skip `*_test.star` files when checking globs or multiple files.
        #[arg(long)]
        no_tests: bool,

        /// Skip `*_eval.star` files when checking globs or multiple files.
        #[arg(long)]
        no_evals: bool,

        /// Emit machine-readable JSON `CheckSuiteReport` on stdout.
        #[arg(long)]
        json: bool,
    },

    /// Run deterministic offline `@starness/test` suites.
    Test {
        /// One or more `*_test.star` files (or directories searched recursively for `*_test.star`).
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Exported variable name holding the `TestSuite` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// Only run scenarios whose name contains this substring.
        #[arg(long)]
        filter: Option<String>,

        /// Emit machine-readable JSON test report.
        #[arg(long)]
        json: bool,
    },

    /// Run live, budgeted `@starness/eval` suites and emit Harbor-compatible `reward.json` + ATIF trajectories.
    Eval {
        /// One or more `*_eval.star` files (or directories searched recursively for `*_eval.star`).
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Exported variable name holding the `EvalSuite` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// Only run cases whose name or tags contain this substring.
        #[arg(long)]
        filter: Option<String>,

        /// Override number of attempts per case.
        #[arg(long)]
        trials: Option<u32>,

        /// Override maximum concurrent trials.
        #[arg(long)]
        concurrency: Option<usize>,

        /// Override hard USD cap for the entire eval suite.
        #[arg(long, value_name = "USD")]
        max_cost_usd: Option<f64>,

        /// Override hard USD cap per individual trial.
        #[arg(long, value_name = "USD")]
        trial_max_cost_usd: Option<f64>,

        /// Optional JSON object merged into every case's context (for model A/B tests and GEPA candidates).
        #[arg(long)]
        context: Option<String>,

        /// Directory to write Harbor-compatible eval artifacts (`summary.json`, `reward.json`, ATIF `trajectory.json`).
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,

        /// Compare results against a previous baseline `summary.json`.
        #[arg(long, value_name = "PATH")]
        compare: Option<PathBuf>,

        /// Emit machine-readable JSON eval report.
        #[arg(long)]
        json: bool,
    },

    /// Render a Mermaid `stateDiagram-v2` graph or simplified JSON graph from a `.star` statechart file.
    Diagram {
        /// Path to the `.star` statechart file.
        file: PathBuf,

        /// Exported variable name holding the `StateChart` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// Output format: `mermaid` (default) or `json` (simplified constellation graph IR).
        #[arg(long, default_value = "mermaid")]
        format: String,
    },

    /// Statically inspect a `.star` statechart's capabilities, secrets, input/context/event schemas, and diagram (zero I/O).
    Inspect {
        /// Path to the `.star` statechart file.
        file: PathBuf,

        /// Exported variable name holding the `StateChart` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// Output format: `human` (default), `json`, or `markdown`.
        #[arg(long, value_name = "FORMAT")]
        format: Option<String>,

        /// Emit machine-readable JSON metadata (shorthand for `--format json`).
        #[arg(long)]
        json: bool,

        /// Omit the Mermaid diagram and simplified graph IR from `--json` output.
        #[arg(long)]
        no_diagram: bool,
    },

    /// Pull a `.star` workflow (and companion `.ui.json`, `_test.star`, `.md`) from any Git repository.
    Pull {
        /// Workflow or repo reference (`github.com/<owner>/<repo>/<path>[@ref]`, `https://...`, or `file://...`).
        target: Option<String>,

        /// List workflows from a repository's `starness.catalog.json` (defaults to `github.com/starness-dev/starness`).
        #[arg(long)]
        list: bool,

        /// Filter `--list` output by category.
        #[arg(long)]
        category: Option<String>,

        /// Filter `--list` output by keyword (matches id, title, description, tags).
        #[arg(long)]
        search: Option<String>,

        /// Destination directory (defaults to `./<slug>/`).
        #[arg(long, short = 'd')]
        dir: Option<PathBuf>,

        /// Pull only the `.star` file (skip `.ui.json`, `_test.star`, and `.md`).
        #[arg(long)]
        minimal: bool,

        /// Overwrite existing files in the destination directory.
        #[arg(long)]
        force: bool,

        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Execute a `.star` statechart with built-in HTTP, command, and ACP drivers.
    Run {
        /// Path to the `.star` statechart file.
        file: PathBuf,

        /// Exported variable name holding the `StateChart` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// JSON object passed as statechart `input` (mutually exclusive with `--context`).
        #[arg(long, value_name = "JSON")]
        input: Option<String>,

        /// Optional JSON object merged into the machine's initial `context` (mutually exclusive with `--input`).
        #[arg(long)]
        context: Option<String>,

        /// Force asynchronous Tokio execution via `StarnessActor`.
        #[arg(long = "async")]
        force_async: bool,

        /// Events to dispatch in order (`EVENT_NAME`, `after:<ms>`, or JSON `'{"type":"APPROVED","amount":250}'`).
        #[arg(short, long = "event")]
        events: Vec<String>,

        /// Stream live newline-delimited events (`EVENT_NAME`, `sleep:<ms>`, or JSON `'{"type":"..."}'`)
        /// from `stdin` while the statechart executes.
        #[arg(long = "events-stdin", alias = "stdin")]
        events_stdin: bool,

        /// Statechart boundary predicate to wait for in async runs: `waiting` (default), `final`, or a specific state ID.
        #[arg(long, default_value = "waiting", value_name = "BOUNDARY")]
        until: String,

        /// Optional safety timeout in milliseconds while waiting for the `--until` boundary.
        #[arg(long = "timeout-ms", value_name = "MS")]
        timeout_ms: Option<u64>,

        /// Run an interactive terminal UI when the statechart waits for human input (renders
        /// `--ui` `json-render` view-sheets or falls back to Layer 1 typed forms and context views).
        #[arg(short = 'i', long = "interactive")]
        interactive: bool,

        /// Optional external `*.ui.json` view-sheet file (or directory) for interactive TUI rendering.
        #[arg(long = "ui", value_name = "PATH")]
        ui: Option<PathBuf>,

        /// Write the full execution trace as JSON Lines to PATH (`-` for stdout; human-readable
        /// progress then moves to stderr). One record per line: `started`, `transition`,
        /// `service_started`, `service_progress`, `service_finished`, `error`, `stopped`, ...
        #[arg(long, value_name = "PATH")]
        trace: Option<String>,

        /// Write a Harbor-compatible ATIF trajectory (`trajectory.json`) to PATH when the run completes.
        #[arg(long, value_name = "PATH")]
        atif: Option<PathBuf>,

        /// Optional hard cap on total tokens (input + output) across all LLM, decision, and ACP calls.
        #[arg(long, value_name = "TOKENS")]
        max_tokens: Option<u64>,

        /// Optional hard cap on metered USD spend across all API-billed calls.
        #[arg(long, value_name = "USD")]
        max_cost_usd: Option<f64>,

        /// Fail immediately if a metered model has no known pricing instead of warning.
        #[arg(long)]
        require_pricing: bool,

        /// Suppress the end-of-run token and cost usage summary.
        #[arg(long)]
        no_usage_summary: bool,

        /// Skip static pre-flight check for required `@starness/secrets` before starting execution.
        #[arg(long)]
        skip_preflight: bool,

        /// Output format: `human` (default), `json`, or `markdown`.
        #[arg(long, value_name = "FORMAT")]
        format: Option<String>,

        /// With `--json`, stream line-delimited JSON (NDJSON) milestones followed by the final `RunResult`.
        #[arg(long)]
        stream: bool,

        /// Emit machine-readable JSON `RunResult` on stdout (shorthand for `--format json`; routes progress logs to stderr).
        #[arg(long)]
        json: bool,
    },

    /// Run one or more `.star` statecharts as a multi-instance HTTP + SSE daemon backed by SQLite.
    Serve {
        /// One or more `.star` files or directories containing `.star` files.
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Exported variable name holding the `StateChart` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// Optional external `*.ui.json` view-sheet file(s) or directory to attach to matching machines.
        #[arg(long = "ui", value_name = "PATH")]
        ui: Vec<PathBuf>,

        /// TCP address to bind (e.g. `127.0.0.1:8080` or `127.0.0.1:0` for an ephemeral port).
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: String,

        /// SQLite database target (`:memory:` by default, or a file path like `./starness.db`).
        #[arg(long, default_value = ":memory:", value_name = "PATH")]
        db: String,

        /// Optional default hard cap on total tokens per instance.
        #[arg(long, value_name = "TOKENS")]
        max_tokens: Option<u64>,

        /// Optional default hard cap on metered USD spend per instance.
        #[arg(long, value_name = "USD")]
        max_cost_usd: Option<f64>,

        /// Fail immediately if a metered model has no known pricing instead of warning.
        #[arg(long)]
        require_pricing: bool,

        /// Bearer token required on protected API routes (`Authorization: Bearer <TOKEN>`).
        /// Prefer setting `STARNESS_SERVE_TOKEN` over passing `--auth-token` on argv so the token
        /// is not visible in process listings.
        #[arg(long = "auth-token", value_name = "TOKEN")]
        auth_token: Option<String>,

        /// Explicitly allow binding without authentication on non-loopback interfaces.
        #[arg(long = "insecure-no-auth")]
        insecure_no_auth: bool,

        /// Allowlisted CORS `Origin` header (repeatable; empty = same-origin only).
        #[arg(long = "cors-origin", value_name = "ORIGIN")]
        cors_origin: Vec<String>,

        /// Allow `DELETE /machines/:machine/instances/:id?purge=true` on terminal instances.
        #[arg(long = "allow-purge")]
        allow_purge: bool,
    },

    /// Expose a `.star` statechart workflow over `stdio` as an Agent Client Protocol (ACP v1) agent.
    Acp {
        /// Path to the `.star` statechart file.
        file: PathBuf,

        /// Exported variable name holding the `StateChart` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,
    },

    /// Expose a `.star` statechart over `stdio` as a Model Context Protocol (MCP) server.
    Mcp {
        /// Path to the `.star` statechart file.
        file: PathBuf,

        /// Exported variable name holding the `StateChart` (auto-discovered when omitted).
        #[arg(long)]
        export: Option<String>,

        /// Spawn a fresh independent statechart instance per tool call when `instance_id` is omitted.
        #[arg(long)]
        ephemeral: bool,
    },

    /// Start the Starlark Language Server Protocol (LSP) server over stdio.
    Lsp,

    /// Manage secrets stored in the OS Keychain (`source = "keychain"` in `@starness/secrets`).
    Secrets {
        #[command(subcommand)]
        action: SecretsCommand,
    },

    /// Manage OAuth 2.1 browser logins for remote MCP servers (`starness.mcp.oauth` in OS Keychain).
    Auth {
        #[command(subcommand)]
        action: AuthCommand,
    },

    /// Inspect or refresh the local `models.dev` model pricing catalog.
    Pricing {
        #[command(subcommand)]
        action: PricingCommand,
    },

    /// Discover and inspect LLM and Decisions API models from the local `models.dev` catalog.
    Models {
        #[command(subcommand)]
        action: ModelsCommand,
    },

    /// Manage Starness Cloud workspaces, deployments, runs, secrets, triggers, domains, exec, and console.
    Cloud {
        #[command(subcommand)]
        action: cloud::CloudCommand,
    },

    /// Authenticate with Starness Cloud via OAuth 2.0 Device Authorization (distinct from `starness auth` for MCP).
    Login(cloud::LoginArgs),

    /// Remove stored Starness Cloud credentials from the OS keyring.
    Logout(cloud::LogoutArgs),

    /// Bundle and deploy a `.star` workflow to Starness Cloud (alias for `starness cloud deploy`).
    Deploy(cloud::DeployArgs),

    /// Open an interactive remote terminal session in a Starness Cloud workspace (alias for `starness cloud console`).
    Console(cloud::ConsoleArgs),

    /// Internal stdio <-> localhost TCP bridge for turn-scoped MCP tools.
    #[command(name = "mcp-bridge", hide = true)]
    McpBridge {
        #[arg(long)]
        addr: String,
    },
}

#[derive(Debug, Subcommand)]
enum ModelsCommand {
    /// List current LLM or Decisions API models from the `models.dev` catalog.
    List {
        /// Filter to one or more providers (comma-separated or repeated, e.g. `--provider openai,anthropic`).
        #[arg(long, value_delimiter = ',')]
        provider: Vec<String>,

        /// Include all 300+ `models.dev` providers instead of only Starness-routable primary providers.
        #[arg(long)]
        all_providers: bool,

        /// Filter by model type (`chat`, `decision`, `all`, or a specific `models.dev` type).
        #[arg(long = "type")]
        model_type: Option<String>,

        /// Require capabilities (comma-separated or repeated: `structured_output`, `tool_call`, `reasoning`, `vision`, `pdf`, `decision`).
        #[arg(long, value_delimiter = ',')]
        capability: Vec<String>,

        /// Case-insensitive substring filter against `provider/model`.
        #[arg(long)]
        search: Option<String>,

        /// Maximum number of models to display (`0` for unlimited).
        #[arg(long, default_value_t = 30)]
        limit: usize,

        /// Include models marked `deprecated`.
        #[arg(long)]
        include_deprecated: bool,

        /// Include dated snapshot aliases (`-YYYYMMDD`, `-YYYY-MM-DD`).
        #[arg(long)]
        include_dated: bool,

        /// Refresh the local `models.dev` cache from upstream before listing.
        #[arg(long)]
        refresh: bool,

        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Show detailed pricing, limits, and capabilities for a specific model.
    Show {
        /// Model ID (e.g. `gpt-6-luna`, `claude-sonnet-4-5`, `typesafe/jev-1.14`).
        model: String,

        /// Optional provider filter (e.g. `openai`, `anthropic`, `google`, `openrouter`).
        #[arg(long)]
        provider: Option<String>,

        /// Refresh the local `models.dev` cache from upstream before looking up.
        #[arg(long)]
        refresh: bool,

        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PricingCommand {
    /// Fetch the latest `https://models.dev/api.json` catalog into the local cache.
    Update {
        /// Emit machine-readable JSON status.
        #[arg(long)]
        json: bool,
    },
    /// Show the active pricing catalog source, cache age, and overrides path.
    Status {
        /// Emit machine-readable JSON status.
        #[arg(long)]
        json: bool,
    },
    /// Look up per-million-token pricing for a `(provider, model)` pair.
    Lookup {
        /// Provider id (e.g. `anthropic`, `openai`, `google`, `openrouter`, `fireworks-ai`).
        provider: String,
        /// Model id (e.g. `claude-sonnet-4-5`, `gpt-4o`).
        model: String,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SecretsCommand {
    /// Store or update a secret in the OS Keychain (reads from `--value` or a single line on stdin).
    Set {
        /// Secret account/key name referenced by `secret("<NAME>", source = "keychain")`.
        name: String,

        /// Keychain service namespace (defaults to `starness`).
        #[arg(long, default_value = starness_runtime::builtins::secrets::DEFAULT_KEYCHAIN_SERVICE)]
        service: String,

        /// Optional machine ID scope (`<machine_id>/<name>`); omit for global default.
        #[arg(long)]
        machine: Option<String>,

        /// Secret value (omit to read from stdin so secrets stay out of shell history).
        #[arg(long)]
        value: Option<String>,
    },

    /// Check whether a secret exists in the OS Keychain without printing its value.
    Check {
        /// Secret account/key name.
        name: String,

        /// Keychain service namespace (defaults to `starness`).
        #[arg(long, default_value = starness_runtime::builtins::secrets::DEFAULT_KEYCHAIN_SERVICE)]
        service: String,

        /// Optional machine ID scope (`<machine_id>/<name>`).
        #[arg(long)]
        machine: Option<String>,
    },

    /// Delete a secret from the OS Keychain.
    Delete {
        /// Secret account/key name.
        name: String,

        /// Keychain service namespace (defaults to `starness`).
        #[arg(long, default_value = starness_runtime::builtins::secrets::DEFAULT_KEYCHAIN_SERVICE)]
        service: String,

        /// Optional machine ID scope (`<machine_id>/<name>`).
        #[arg(long)]
        machine: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Authenticate with a remote MCP server via OAuth 2.1 PKCE browser login.
    Login {
        /// Remote MCP server URL (e.g. `https://mcp.linear.app/mcp`).
        url: String,

        /// Optional machine ID scope (`<machine_id>/<url>`); omit for global default.
        #[arg(long)]
        machine: Option<String>,

        /// Optional explicit OAuth scopes (repeatable). Omit to auto-select from server metadata.
        #[arg(long = "scope")]
        scopes: Vec<String>,

        /// Print the authorization URL without automatically opening the system browser.
        #[arg(long)]
        no_open: bool,
    },

    /// Remove stored OAuth 2.1 credentials for a remote MCP server from the OS Keychain.
    Logout {
        /// Remote MCP server URL.
        url: String,

        /// Optional machine ID scope (`<machine_id>/<url>`).
        #[arg(long)]
        machine: Option<String>,
    },

    /// Check whether OAuth 2.1 credentials are stored for a remote MCP server.
    Status {
        /// Remote MCP server URL.
        url: String,

        /// Optional machine ID scope (checks `<machine_id>/<url>`, then global fallback).
        #[arg(long)]
        machine: Option<String>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Commands::Check {
            files,
            export,
            ui,
            no_tests,
            no_evals,
            json,
        } => run_check(&files, export.as_deref(), &ui, no_tests, no_evals, json),
        Commands::Test {
            paths,
            export,
            filter,
            json,
        } => run_test(&paths, export.as_deref(), filter.as_deref(), json),
        Commands::Eval {
            paths,
            export,
            filter,
            trials,
            concurrency,
            max_cost_usd,
            trial_max_cost_usd,
            context,
            out,
            compare,
            json,
        } => run_eval(
            &paths,
            export.as_deref(),
            filter.as_deref(),
            trials,
            concurrency,
            max_cost_usd,
            trial_max_cost_usd,
            context.as_deref(),
            out.as_deref(),
            compare.as_deref(),
            json,
        ),
        Commands::Diagram {
            file,
            export,
            format,
        } => run_diagram(&file, export.as_deref(), &format),
        Commands::Inspect {
            file,
            export,
            format,
            json,
            no_diagram,
        } => {
            let fmt = match resolve_output_format(json, format.as_deref()) {
                Ok(f) => f,
                Err(msg) => {
                    eprintln!("ERROR {msg}");
                    return ExitCode::from(1);
                }
            };
            run_inspect(&file, export.as_deref(), fmt, no_diagram)
        }
        Commands::Pull {
            target,
            list,
            category,
            search,
            dir,
            minimal,
            force,
            json,
        } => pull::run_pull(pull::PullOptions {
            target,
            list,
            category,
            search,
            dir,
            minimal,
            force,
            json,
        }),
        Commands::Run {
            file,
            export,
            input,
            context,
            force_async,
            events,
            events_stdin,
            until,
            timeout_ms,
            interactive,
            ui,
            trace,
            atif,
            max_tokens,
            max_cost_usd,
            require_pricing,
            no_usage_summary,
            skip_preflight,
            format,
            stream,
            json,
        } => {
            let output_format = match resolve_output_format(json, format.as_deref()) {
                Ok(f) => f,
                Err(msg) => {
                    eprintln!("ERROR {msg}");
                    if json {
                        print_run_result_json(&RunResult::from_error("", msg, 0), false);
                    }
                    return ExitCode::from(1);
                }
            };
            if output_format != CliOutputFormat::Human {
                HUMAN_TO_STDERR.store(true, Ordering::Relaxed);
            }
            let cli_budget = match build_cli_budget(max_tokens, max_cost_usd, require_pricing) {
                Ok(b) => b,
                Err(msg) => {
                    eprintln!("ERROR {msg}");
                    if output_format == CliOutputFormat::Json {
                        print_run_result_json(&RunResult::from_error("", msg, 0), stream);
                    }
                    return ExitCode::from(1);
                }
            };
            run_execute(
                &file,
                export.as_deref(),
                input.as_deref(),
                context.as_deref(),
                force_async,
                &events,
                events_stdin,
                &until,
                timeout_ms,
                interactive,
                ui.as_deref(),
                trace.as_deref(),
                atif.as_deref(),
                cli_budget,
                no_usage_summary,
                skip_preflight,
                output_format,
                stream,
            )
        }
        Commands::Serve {
            paths,
            export,
            ui,
            bind,
            db,
            max_tokens,
            max_cost_usd,
            require_pricing,
            auth_token,
            insecure_no_auth,
            cors_origin,
            allow_purge,
        } => {
            let cli_budget = match build_cli_budget(max_tokens, max_cost_usd, require_pricing) {
                Ok(b) => b,
                Err(msg) => {
                    eprintln!("ERROR {msg}");
                    return ExitCode::from(1);
                }
            };
            let auth_token = match auth_token.or_else(|| std::env::var("STARNESS_SERVE_TOKEN").ok()) {
                Some(raw) if raw.trim().is_empty() => {
                    eprintln!("ERROR --auth-token / STARNESS_SERVE_TOKEN must not be empty");
                    return ExitCode::from(1);
                }
                Some(raw) => Some(secrecy::SecretString::from(raw.trim().to_owned())),
                None => None,
            };
            run_serve(
                &paths,
                export.as_deref(),
                &ui,
                &bind,
                &db,
                cli_budget,
                auth_token,
                insecure_no_auth,
                cors_origin,
                allow_purge,
            )
        }
        Commands::Acp { file, export } => run_acp_server(&file, export.as_deref()),
        Commands::Mcp {
            file,
            export,
            ephemeral,
        } => run_mcp_server(&file, export.as_deref(), ephemeral),
        Commands::Lsp => run_lsp(),
        Commands::Secrets { action } => run_secrets(action),
        Commands::Auth { action } => run_auth(action),
        Commands::Pricing { action } => run_pricing(action),
        Commands::Models { action } => run_models(action),
        Commands::Cloud { action } => cloud::run_cloud(action),
        Commands::Login(args) => cloud::run_login(args),
        Commands::Logout(args) => cloud::run_logout(args),
        Commands::Deploy(args) => cloud::run_deploy(args),
        Commands::Console(args) => cloud::run_console(args),
        Commands::McpBridge { addr } => run_mcp_bridge(&addr),
    }
}

fn build_cli_budget(
    max_tokens: Option<u64>,
    max_cost_usd: Option<f64>,
    require_pricing: bool,
) -> Result<Option<starness_ir::BudgetOverride>, String> {
    if max_tokens.is_none() && max_cost_usd.is_none() && !require_pricing {
        return Ok(None);
    }
    let ov = starness_ir::BudgetOverride {
        max_tokens,
        max_cost_usd,
        require_pricing: require_pricing.then_some(true),
        ..starness_ir::BudgetOverride::default()
    };
    ov.validate()?;
    Ok(Some(ov))
}

fn run_models(action: ModelsCommand) -> ExitCode {
    let maybe_refresh = |refresh: bool| -> Result<(), String> {
        if !refresh {
            return Ok(());
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("building Tokio runtime: {e}"))?;
        rt.block_on(PricingService::global().refresh_now())
            .map(|_| ())
            .map_err(|e| format!("refreshing models.dev catalog: {e:#}"))
    };

    match action {
        ModelsCommand::List {
            provider,
            all_providers,
            model_type,
            capability,
            search,
            limit,
            include_deprecated,
            include_dated,
            refresh,
            json,
        } => {
            if let Err(msg) = maybe_refresh(refresh) {
                eprintln!("ERROR {msg}");
                return ExitCode::from(1);
            }
            let filter = ModelListFilter {
                providers: provider,
                all_providers,
                model_type,
                capabilities: capability,
                search,
                include_deprecated,
                include_dated_aliases: include_dated,
                limit,
            };
            let rows = PricingService::global().list_models(&filter);
            if json {
                match serde_json::to_string_pretty(&rows) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("ERROR serializing models list: {e}");
                        return ExitCode::from(1);
                    }
                }
                return ExitCode::SUCCESS;
            }
            if rows.is_empty() {
                println!("No matching models found (try `--all-providers`, `--type all`, or `--refresh`).");
                return ExitCode::SUCCESS;
            }
            println!(
                "{:<22} {:<38} {:<9} {:<10} {:<17} {:<8} CAPS",
                "PROVIDER", "MODEL", "TYPE", "RELEASE", "COST $/1M (I/O)", "CTX"
            );
            for r in &rows {
                let release = r.release_date.as_deref().unwrap_or("-");
                let cost = format!(
                    "${:.3}/${:.3}",
                    r.pricing.input_per_million, r.pricing.output_per_million
                );
                let ctx = r
                    .context_limit
                    .map(format_compact_tokens)
                    .unwrap_or_else(|| "-".to_owned());
                let caps = format_model_caps(r);
                println!(
                    "{:<22} {:<38} {:<9} {:<10} {:<17} {:<8} {}",
                    r.provider, r.model, r.model_type, release, cost, ctx, caps
                );
            }
            ExitCode::SUCCESS
        }
        ModelsCommand::Show {
            model,
            provider,
            refresh,
            json,
        } => {
            if let Err(msg) = maybe_refresh(refresh) {
                eprintln!("ERROR {msg}");
                return ExitCode::from(1);
            }
            let rows = PricingService::global().lookup_model(provider.as_deref(), &model);
            if rows.is_empty() {
                eprintln!(
                    "ERROR model `{model}` not found in local catalog (try `starness models list --search {model}` or `--refresh`)"
                );
                return ExitCode::from(1);
            }
            if json {
                match serde_json::to_string_pretty(&rows) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("ERROR serializing model details: {e}");
                        return ExitCode::from(1);
                    }
                }
                return ExitCode::SUCCESS;
            }
            for (idx, r) in rows.iter().enumerate() {
                if idx > 0 {
                    println!("---");
                }
                println!("Provider           : {}", r.provider);
                println!("Model              : {}", r.model);
                println!("Type               : {}", r.model_type);
                println!("Decisions API      : {}", if r.supports_decisions { "yes" } else { "no" });
                if let Some(ref rd) = r.release_date {
                    println!("Release date       : {rd}");
                }
                if let Some(ref st) = r.status {
                    println!("Status             : {st}");
                }
                println!(
                    "Pricing (per 1M)   : input=${:.4}, output=${:.4}{}{}",
                    r.pricing.input_per_million,
                    r.pricing.output_per_million,
                    r.pricing
                        .cache_read_per_million
                        .map(|c| format!(", cache_read=${c:.4}"))
                        .unwrap_or_default(),
                    r.pricing
                        .cache_write_per_million
                        .map(|c| format!(", cache_write=${c:.4}"))
                        .unwrap_or_default(),
                );
                if let Some(ctx) = r.context_limit {
                    println!("Context limit      : {} ({})", ctx, format_compact_tokens(ctx));
                }
                if let Some(out) = r.output_limit {
                    println!("Output limit       : {} ({})", out, format_compact_tokens(out));
                }
                println!("Capabilities       : {}", format_model_caps(r));
                println!("Input modalities   : {}", r.input_modalities.join(", "));
            }
            ExitCode::SUCCESS
        }
    }
}

fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

fn format_model_caps(r: &ModelCatalogRow) -> String {
    let mut caps = Vec::new();
    if r.supports_decisions {
        caps.push("decision");
    }
    if r.structured_output {
        caps.push("schema");
    }
    if r.tool_call {
        caps.push("tools");
    }
    if r.reasoning {
        caps.push("reasoning");
    }
    if r.input_modalities
        .iter()
        .any(|m| m.eq_ignore_ascii_case("image"))
    {
        caps.push("vision");
    }
    if r.input_modalities
        .iter()
        .any(|m| m.eq_ignore_ascii_case("pdf"))
    {
        caps.push("pdf");
    }
    if caps.is_empty() {
        "-".to_owned()
    } else {
        caps.join(",")
    }
}

fn print_model_diagnostics(diagnostics: &[StructuredDiagnostic], err_paint: Paint) -> bool {
    let mut has_error = false;
    for d in diagnostics {
        if d.severity == "error" {
            has_error = true;
            eprintln!("{} {}", err_paint.red_bold("ERROR"), d.message);
        } else {
            eprintln!("{} {}", err_paint.yellow_bold("WARN"), d.message);
        }
    }
    has_error
}

fn run_pricing(action: PricingCommand) -> ExitCode {
    use starness_runtime::PricingService;

    match action {
        PricingCommand::Status { json } => {
            let status = PricingService::global().status();
            if json {
                match serde_json::to_string_pretty(&status) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("ERROR serializing pricing status: {e}");
                        return ExitCode::from(1);
                    }
                }
            } else {
                println!("Pricing catalog source : {}", status.source);
                println!("Providers / models     : {} / {}", status.provider_count, status.model_count);
                println!("Local cache path       : {} (exists={})", status.cache_path.display(), status.cache_exists);
                if let Some(age) = status.cache_age_secs {
                    println!("Cache age              : {}s", age);
                }
                println!(
                    "User overrides path    : {} ({} entries)",
                    status.overrides_path.display(),
                    status.overrides_count
                );
            }
            ExitCode::SUCCESS
        }
        PricingCommand::Update { json } => {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("ERROR building Tokio runtime: {err}");
                    return ExitCode::from(1);
                }
            };
            match rt.block_on(PricingService::global().refresh_now()) {
                Ok(status) => {
                    if json {
                        if let Ok(s) = serde_json::to_string_pretty(&status) {
                            println!("{s}");
                        }
                    } else {
                        println!(
                            "Updated pricing cache at {} ({} providers, {} models)",
                            status.cache_path.display(),
                            status.provider_count,
                            status.model_count
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("ERROR updating pricing catalog: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        PricingCommand::Lookup {
            provider,
            model,
            json,
        } => {
            match PricingService::global().lookup(&provider, &model) {
                Some((pricing, source)) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "provider": provider,
                                "model": model,
                                "source": source,
                                "pricing": pricing,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "{provider}:{model} ({source:?}): input=${}/M, output=${}/M, cache_read={}, cache_write={}",
                            pricing.input_per_million,
                            pricing.output_per_million,
                            pricing
                                .cache_read_per_million
                                .map(|v| format!("${v}/M"))
                                .unwrap_or_else(|| "-".to_owned()),
                            pricing
                                .cache_write_per_million
                                .map(|v| format!("${v}/M"))
                                .unwrap_or_else(|| "-".to_owned()),
                        );
                    }
                    ExitCode::SUCCESS
                }
                None => {
                    eprintln!("No pricing found for `{provider}:{model}`");
                    ExitCode::from(1)
                }
            }
        }
    }
}

fn run_auth(action: AuthCommand) -> ExitCode {
    use starness_runtime::{mcp_oauth_login, mcp_oauth_logout, mcp_oauth_status};

    match action {
        AuthCommand::Login {
            url,
            machine,
            scopes,
            no_open,
        } => {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("ERROR building Tokio runtime: {err}");
                    return ExitCode::from(1);
                }
            };
            match rt.block_on(mcp_oauth_login(
                &url,
                machine.as_deref(),
                &scopes,
                no_open,
            )) {
                Ok(summary) => {
                    println!(
                        "OK logged into `{}` (stored in OS keychain service `{}` account `{}`)",
                        summary.url, summary.service, summary.account
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("ERROR {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        AuthCommand::Logout { url, machine } => match mcp_oauth_logout(&url, machine.as_deref()) {
            Ok(true) => {
                println!("OK removed OAuth credentials for `{url}`");
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("OK no OAuth credentials found for `{url}`");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("ERROR {err:#}");
                ExitCode::from(1)
            }
        },
        AuthCommand::Status { url, machine } => match mcp_oauth_status(&url, machine.as_deref()) {
            Ok(Some(account)) => {
                println!("OK authenticated for `{url}` (keychain account `{account}`)");
                ExitCode::SUCCESS
            }
            Ok(None) => {
                eprintln!("MISSING not logged into `{url}` (run `starness auth login {url}`)");
                ExitCode::from(1)
            }
            Err(err) => {
                eprintln!("ERROR {err:#}");
                ExitCode::from(1)
            }
        },
    }
}

fn run_secrets(action: SecretsCommand) -> ExitCode {
    use secrecy::{ExposeSecret, SecretString};
    use starness_runtime::builtins::secrets::{
        keychain_delete, keychain_exists, keychain_set, scoped_keychain_account,
    };

    match action {
        SecretsCommand::Set {
            name,
            service,
            machine,
            value,
        } => {
            let account = scoped_keychain_account(machine.as_deref(), &name);
            let secret_val: SecretString = match value {
                Some(v) => SecretString::from(v),
                None => match read_secret_from_stdin(&account) {
                    Ok(v) => SecretString::from(v),
                    Err(err) => {
                        eprintln!("ERROR reading secret from stdin: {err}");
                        return ExitCode::from(1);
                    }
                },
            };
            if secret_val.expose_secret().is_empty() {
                eprintln!("ERROR secret value for `{account}` must not be empty");
                return ExitCode::from(1);
            }
            match keychain_set(&service, &account, &secret_val) {
                Ok(()) => {
                    println!("OK stored secret `{account}` in OS keychain (service `{service}`)");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("ERROR {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        SecretsCommand::Check {
            name,
            service,
            machine,
        } => {
            let account = scoped_keychain_account(machine.as_deref(), &name);
            match keychain_exists(&service, &account) {
                Ok(true) => {
                    println!("OK secret `{account}` is present in OS keychain (service `{service}`)");
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    eprintln!(
                        "MISSING secret `{account}` not found in OS keychain (service `{service}`)"
                    );
                    ExitCode::from(1)
                }
                Err(err) => {
                    eprintln!("ERROR {err:#}");
                    ExitCode::from(1)
                }
            }
        }
        SecretsCommand::Delete {
            name,
            service,
            machine,
        } => {
            let account = scoped_keychain_account(machine.as_deref(), &name);
            match keychain_delete(&service, &account) {
                Ok(true) => {
                    println!("OK deleted secret `{account}` from OS keychain (service `{service}`)");
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    println!(
                        "OK secret `{account}` was already absent in OS keychain (service `{service}`)"
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("ERROR {err:#}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

/// Reads a secret from stdin. When stdin is an interactive TTY, prompts on stderr and disables
/// terminal echo via raw mode so the secret is never printed to the screen; when piped, reads a
/// single trimmed line from stdin.
fn read_secret_from_stdin(account: &str) -> std::io::Result<String> {
    use std::io::{IsTerminal, Write};

    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }

    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    struct RawModeGuard;
    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
        }
    }

    eprint!("Enter secret for `{account}` (hidden): ");
    let _ = std::io::stderr().flush();

    enable_raw_mode()?;
    let _guard = RawModeGuard;
    let mut buf = String::new();

    loop {
        match read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Enter => break,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    drop(_guard);
                    eprintln!();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled",
                    ));
                }
                KeyCode::Esc => {
                    drop(_guard);
                    eprintln!();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled",
                    ));
                }
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    buf.push(c);
                }
                _ => {}
            },
            Event::Paste(text) => {
                buf.push_str(text.trim_end_matches(['\r', '\n']));
            }
            _ => {}
        }
    }

    drop(_guard);
    eprintln!();
    Ok(buf)
}

fn run_mcp_bridge(addr: &str) -> ExitCode {
    let token_env = starness_runtime::builtins::mcp::MCP_BRIDGE_TOKEN_ENV;
    let token = match std::env::var(token_env) {
        Ok(val) if !val.trim().is_empty() => val,
        _ => {
            eprintln!("error: missing required environment variable `{token_env}` for mcp-bridge");
            return ExitCode::FAILURE;
        }
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: failed to initialize Tokio runtime for mcp-bridge: {err}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(starness_runtime::builtins::mcp::run_stdio_bridge(addr, &token)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: mcp-bridge failed: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn collect_ui_sheet_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            let entries = std::fs::read_dir(path)
                .map_err(|err| format!("failed reading directory `{}`: {err}", path.display()))?;
            let mut dir_files = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|err| {
                    format!("failed reading entry in `{}`: {err}", path.display())
                })?;
                let p = entry.path();
                if p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(".ui.json"))
                {
                    dir_files.push(p);
                }
            }
            dir_files.sort();
            files.extend(dir_files);
        } else if path.is_file() {
            files.push(path.clone());
        } else {
            return Err(format!("UI view-sheet path `{}` does not exist", path.display()));
        }
    }
    Ok(files)
}

fn load_ui_view_sheets(paths: &[PathBuf]) -> Result<HashMap<String, (PathBuf, UiViewSheet)>, String> {
    let files = collect_ui_sheet_files(paths)?;
    let mut map = HashMap::new();
    for file in files {
        let raw = std::fs::read_to_string(&file)
            .map_err(|err| format!("failed reading `{}`: {err}", file.display()))?;
        let sheet = UiViewSheet::from_json_str(&raw)
            .map_err(|err| format!("invalid UI view-sheet JSON in `{}`: {err}", file.display()))?;
        if sheet.machine.trim().is_empty() {
            return Err(format!(
                "UI view-sheet `{}` is missing a non-empty `machine` id",
                file.display()
            ));
        }
        let machine_id = sheet.machine.clone();
        if let Some((prev, _)) = map.insert(machine_id.clone(), (file.clone(), sheet)) {
            return Err(format!(
                "duplicate UI view-sheet for machine `{machine_id}` in `{}` and `{}`",
                prev.display(),
                file.display(),
            ));
        }
    }
    Ok(map)
}

fn eprint_compile_error(file: &Path, err: &ChartCompileError, err_paint: Paint) {
    if let Some((diagnostics, sources)) = err.ir_diagnostics() {
        eprintln!(
            "{}",
            format_ir_diagnostics(
                diagnostics,
                sources,
                DiagnosticRenderOptions {
                    color: err_paint.enabled,
                },
            )
        );
    } else {
        eprintln!("{} {}:\n{err}", err_paint.red_bold("ERROR"), file.display());
    }
}

fn run_check(
    files: &[PathBuf],
    export: Option<&str>,
    ui_paths: &[PathBuf],
    no_tests: bool,
    no_evals: bool,
    json_output: bool,
) -> ExitCode {
    let out_paint = Paint::stdout();
    let err_paint = Paint::stderr();
    let total_start = Instant::now();

    let mut ui_sheets = match load_ui_view_sheets(ui_paths) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("{} {msg}", err_paint.red_bold("ERROR"));
            if json_output {
                let ui_file = ui_paths
                    .first()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let report = CheckSuiteReport::from_files(
                    vec![CheckFileReport {
                        ok: false,
                        file: ui_file.clone(),
                        kind: "ui_sheet".to_owned(),
                        machine_id: None,
                        diagnostics: vec![StructuredDiagnostic::error(
                            Some("ui-load-error"),
                            msg,
                            (!ui_file.is_empty()).then_some(ui_file),
                            None,
                            None,
                            None::<String>,
                        )],
                        duration_ms: duration_ms_u64(total_start.elapsed()),
                    }],
                    duration_ms_u64(total_start.elapsed()),
                );
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            }
            return ExitCode::from(1);
        }
    };

    let mut had_error = false;
    let mut passed_count = 0usize;
    let mut failed_count = 0usize;
    let mut file_reports: Vec<CheckFileReport> = Vec::new();

    for file in files {
        if let Some(name) = file.file_name().and_then(|n| n.to_str()) {
            if no_tests && name.ends_with("_test.star") {
                continue;
            }
            if no_evals && name.ends_with("_eval.star") {
                continue;
            }
        }
        let file_start = Instant::now();
        let file_display = file.display().to_string();
        match compile_starlark_artifact_file(file, export) {
            Ok(CompiledArtifact::Chart(compiled)) => {
                let mut diagnostics = validate_chart_models(&file_display, &compiled);
                let has_model_err = print_model_diagnostics(&diagnostics, err_paint);
                if has_model_err {
                    had_error = true;
                    failed_count += 1;
                    ui_sheets.remove(&compiled.ir.id);
                    file_reports.push(CheckFileReport {
                        ok: false,
                        file: file_display,
                        kind: "statechart".to_owned(),
                        machine_id: Some(compiled.ir.id.clone()),
                        diagnostics,
                        duration_ms: duration_ms_u64(file_start.elapsed()),
                    });
                    continue;
                }
                if let Some((ui_path, sheet)) = ui_sheets.remove(&compiled.ir.id) {
                    match sheet.validate_against_spanned(&compiled.ir) {
                        Ok(()) => {
                            passed_count += 1;
                            if !json_output {
                                println!(
                                    "{} {} (machine `{}`, initial `{}`, ui `{}`)",
                                    out_paint.green_bold("OK"),
                                    out_paint.bold(&file_display),
                                    compiled.ir.id,
                                    compiled.ir.initial,
                                    ui_path.display()
                                );
                                println!(
                                    "{}",
                                    format_chart_check_details(
                                        &compiled,
                                        file_start.elapsed(),
                                        out_paint
                                    )
                                );
                            }
                            file_reports.push(CheckFileReport {
                                ok: true,
                                file: file_display,
                                kind: "statechart".to_owned(),
                                machine_id: Some(compiled.ir.id.clone()),
                                diagnostics,
                                duration_ms: duration_ms_u64(file_start.elapsed()),
                            });
                        }
                        Err(diags) => {
                            had_error = true;
                            failed_count += 1;
                            let ui_display = ui_path.display().to_string();
                            for d in &diags {
                                diagnostics.push(StructuredDiagnostic::from_ir_diagnostic(
                                    d,
                                    Some(&ui_display),
                                ));
                            }
                            eprintln!(
                                "{} {} (ui `{}`):\n{}",
                                err_paint.red_bold("ERROR"),
                                file.display(),
                                ui_path.display(),
                                format_ir_diagnostics(
                                    &diags,
                                    &compiled.loaded_sources,
                                    DiagnosticRenderOptions {
                                        color: err_paint.enabled,
                                    },
                                )
                            );
                            file_reports.push(CheckFileReport {
                                ok: false,
                                file: file_display,
                                kind: "statechart".to_owned(),
                                machine_id: Some(compiled.ir.id.clone()),
                                diagnostics,
                                duration_ms: duration_ms_u64(file_start.elapsed()),
                            });
                        }
                    }
                } else {
                    passed_count += 1;
                    if !json_output {
                        println!(
                            "{} {} (machine `{}`, initial `{}`)",
                            out_paint.green_bold("OK"),
                            out_paint.bold(&file_display),
                            compiled.ir.id,
                            compiled.ir.initial
                        );
                        println!(
                            "{}",
                            format_chart_check_details(&compiled, file_start.elapsed(), out_paint)
                        );
                    }
                    file_reports.push(CheckFileReport {
                        ok: true,
                        file: file_display,
                        kind: "statechart".to_owned(),
                        machine_id: Some(compiled.ir.id.clone()),
                        diagnostics,
                        duration_ms: duration_ms_u64(file_start.elapsed()),
                    });
                }
            }
            Ok(CompiledArtifact::TestSuite(suite)) => {
                if no_tests {
                    continue;
                }
                passed_count += 1;
                if !json_output {
                    let stats = suite.chart.ir.ir_summary();
                    println!(
                        "{} {} (test suite for `{}`, {} scenario(s))",
                        out_paint.green_bold("OK"),
                        out_paint.bold(&file_display),
                        suite.chart.ir.id,
                        suite.scenarios.len()
                    );
                    let elapsed = format_elapsed(file_start.elapsed());
                    let detail = format!(
                        "{} states · {} transitions · {} scenarios · stubbed static check · {elapsed} · $0 spent",
                        stats.total_states,
                        stats.transitions,
                        suite.scenarios.len(),
                    );
                    println!(
                        "   {} {}",
                        out_paint.green_bold("✓"),
                        out_paint.dim(&detail)
                    );
                }
                file_reports.push(CheckFileReport {
                    ok: true,
                    file: file_display,
                    kind: "test_suite".to_owned(),
                    machine_id: Some(suite.chart.ir.id.clone()),
                    diagnostics: Vec::new(),
                    duration_ms: duration_ms_u64(file_start.elapsed()),
                });
            }
            Ok(CompiledArtifact::EvalSuite(suite)) => {
                if no_evals {
                    continue;
                }
                let diagnostics = validate_chart_models(&file_display, &suite.chart);
                let has_model_err = print_model_diagnostics(&diagnostics, err_paint);
                if has_model_err {
                    had_error = true;
                    failed_count += 1;
                    file_reports.push(CheckFileReport {
                        ok: false,
                        file: file_display,
                        kind: "eval_suite".to_owned(),
                        machine_id: Some(suite.chart.ir.id.clone()),
                        diagnostics,
                        duration_ms: duration_ms_u64(file_start.elapsed()),
                    });
                    continue;
                }
                passed_count += 1;
                if !json_output {
                    println!(
                        "{} {} (eval suite for `{}`, {} grader(s), {} trial(s)/case)",
                        out_paint.green_bold("OK"),
                        out_paint.bold(&file_display),
                        suite.chart.ir.id,
                        suite.spec.graders.len(),
                        suite.spec.trials
                    );
                    println!(
                        "{}",
                        format_chart_check_details(&suite.chart, file_start.elapsed(), out_paint)
                    );
                }
                file_reports.push(CheckFileReport {
                    ok: true,
                    file: file_display,
                    kind: "eval_suite".to_owned(),
                    machine_id: Some(suite.chart.ir.id.clone()),
                    diagnostics,
                    duration_ms: duration_ms_u64(file_start.elapsed()),
                });
            }
            Err(err) => {
                had_error = true;
                failed_count += 1;
                eprint_compile_error(file, &err, err_paint);
                file_reports.push(CheckFileReport {
                    ok: false,
                    file: file_display.clone(),
                    kind: "unknown".to_owned(),
                    machine_id: None,
                    diagnostics: StructuredDiagnostic::from_compile_error(&file_display, &err),
                    duration_ms: duration_ms_u64(file_start.elapsed()),
                });
            }
        }
    }
    for (machine_id, (ui_path, _)) in ui_sheets {
        had_error = true;
        failed_count += 1;
        let ui_display = ui_path.display().to_string();
        let msg = format!(
            "UI view-sheet `{ui_display}` targets machine `{machine_id}`, which was not among the checked `.star` files"
        );
        eprintln!("{} {msg}", err_paint.red_bold("ERROR"));
        file_reports.push(CheckFileReport {
            ok: false,
            file: ui_display.clone(),
            kind: "ui_sheet".to_owned(),
            machine_id: Some(machine_id),
            diagnostics: vec![StructuredDiagnostic::error(
                Some("unmatched-ui-sheet"),
                msg,
                Some(ui_display),
                None,
                None,
                None::<String>,
            )],
            duration_ms: 0,
        });
    }

    if json_output {
        let suite =
            CheckSuiteReport::from_files(file_reports, duration_ms_u64(total_start.elapsed()));
        println!(
            "{}",
            serde_json::to_string_pretty(&suite).unwrap_or_default()
        );
    } else {
        let total_checked = passed_count + failed_count;
        if total_checked > 1 {
            let elapsed = format_elapsed(total_start.elapsed());
            let p_str = if passed_count > 0 {
                out_paint.green_bold(&format!("{passed_count} passed"))
            } else {
                format!("{passed_count} passed")
            };
            let f_str = if failed_count > 0 {
                out_paint.red_bold(&format!("{failed_count} failed"))
            } else {
                out_paint.dim(&format!("{failed_count} failed"))
            };
            println!(
                "\n{} {total_checked} files checked: {p_str}, {f_str} {}",
                out_paint.bold("Summary:"),
                out_paint.dim(&format!("in {elapsed} ($0 spent)"))
            );
        }
    }

    if had_error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn collect_eval_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| format!("failed to read directory `{}`: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|de| de.path()))
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk_dir(&p, out)?;
            } else if p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("_eval.star"))
            {
                out.push(p);
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk_dir(p, &mut out)?;
        } else if p.is_file() {
            out.push(p.clone());
        } else {
            return Err(format!("eval path `{}` does not exist", p.display()));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn run_eval(
    paths: &[PathBuf],
    export: Option<&str>,
    filter: Option<&str>,
    trials: Option<u32>,
    concurrency: Option<usize>,
    max_cost_usd: Option<f64>,
    trial_max_cost_usd: Option<f64>,
    context_override: Option<&str>,
    out_dir: Option<&Path>,
    compare_path: Option<&Path>,
    json_output: bool,
) -> ExitCode {
    let fail_eval_early = |msg: String| -> ExitCode {
        eprintln!("ERROR {msg}");
        if json_output {
            let payload = serde_json::json!({
                "schema_version": HEADLESS_SCHEMA_VERSION,
                "ok": false,
                "error": msg,
                "suites": [],
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
            );
        }
        ExitCode::from(1)
    };

    let files = match collect_eval_files(paths) {
        Ok(f) => f,
        Err(msg) => {
            return fail_eval_early(msg);
        }
    };
    if files.is_empty() {
        return fail_eval_early("no `*_eval.star` files found".to_owned());
    }

    let parsed_context = match context_override {
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) if v.is_object() => Some(v),
            Ok(_) => {
                return fail_eval_early("`--context` must be a JSON object".to_owned());
            }
            Err(e) => {
                return fail_eval_early(format!("parsing `--context` JSON: {e}"));
            }
        },
        None => None,
    };

    let baseline: Option<EvalSuiteReport> = match compare_path {
        Some(p) => match std::fs::read_to_string(p)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<EvalSuiteReport>(&s).map_err(|e| e.to_string()))
        {
            Ok(b) => Some(b),
            Err(e) => {
                return fail_eval_early(format!("reading baseline `{}`: {e}", p.display()));
            }
        },
        None => None,
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            return fail_eval_early(format!("building Tokio runtime: {err}"));
        }
    };

    let mut had_error = false;
    let mut suite_entries: Vec<Value> = Vec::new();

    for file in &files {
        let file_display = file.display().to_string();
        let suite = match compile_eval_suite_file(file, export) {
            Ok(s) => s,
            Err(err) => {
                had_error = true;
                eprintln!("ERROR {file_display}:\n{err}");
                let diagnostics = StructuredDiagnostic::from_compile_error(&file_display, &err);
                suite_entries.push(serde_json::json!({
                    "file": file_display,
                    "ok": false,
                    "error": err.to_string(),
                    "diagnostics": diagnostics,
                    "report": Value::Null,
                    "comparison": Value::Null,
                }));
                continue;
            }
        };

        let suite_out_dir = out_dir.map(|base| {
            if files.len() > 1 {
                let stem = file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("suite");
                base.join(stem)
            } else {
                base.to_path_buf()
            }
        });

        let opts = EvalRunOptions {
            filter: filter.map(ToOwned::to_owned),
            trials_override: trials,
            concurrency_override: concurrency,
            max_cost_usd_override: max_cost_usd,
            trial_max_cost_usd_override: trial_max_cost_usd,
            context_override: parsed_context.clone(),
            output_dir: suite_out_dir,
            ..Default::default()
        };

        let report = match rt.block_on(run_eval_suite(&suite, &opts)) {
            Ok(r) => r,
            Err(err) => {
                had_error = true;
                let msg = format!("{err:#}");
                eprintln!("ERROR running eval `{file_display}`: {msg}");
                suite_entries.push(serde_json::json!({
                    "file": file_display,
                    "ok": false,
                    "error": msg,
                    "diagnostics": [],
                    "report": Value::Null,
                    "comparison": Value::Null,
                }));
                continue;
            }
        };

        let cmp = baseline
            .as_ref()
            .map(|b| compare_eval_reports(b, &report));

        if !json_output {
            println!(
                "EVAL {} (machine `{}`, {} case(s), {} trial(s), score={:.3}, pass_rate={:.1}%, cost=${:.4}, avg={}ms)",
                file.display(),
                report.machine_id,
                report.total_cases,
                report.completed_trials,
                report.mean_score,
                report.pass_rate * 100.0,
                report.total_cost_usd,
                report.mean_duration_ms
            );
            if report.skipped_budget_trials > 0 {
                println!(
                    "  NOTE {} trial(s) skipped due to suite max_cost_usd cap",
                    report.skipped_budget_trials
                );
            }
            if !report.service_error_counts.is_empty() {
                let summary = report
                    .service_error_counts
                    .iter()
                    .map(|(src, cnt)| {
                        if let Some(sample) = report.service_error_samples.get(src) {
                            format!("{src}={cnt} (e.g. {sample})")
                        } else {
                            format!("{src}={cnt}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                eprintln!("  WARN service errors detected across trials: {summary}");
            }
            for c in &report.cases {
                let status = if c.pass_at_k { "PASS" } else { "FAIL" };
                println!(
                    "  {status} {} (score={:.3}, pass_rate={:.0}%, cost=${:.4}, {}ms)",
                    c.case_name,
                    c.mean_score,
                    c.pass_rate * 100.0,
                    c.mean_cost_usd,
                    c.mean_duration_ms
                );
            }
            if let Some(ref delta) = cmp {
                println!(
                    "  DIFF vs `{}`: score={:+.3}, pass_rate={:+.1}%, cost={:+.4} USD, latency={:+}ms",
                    delta.baseline_suite,
                    delta.mean_score_delta,
                    delta.pass_rate_delta * 100.0,
                    delta.total_cost_usd_delta,
                    delta.mean_duration_ms_delta
                );
            }
            if let Some(ref dir) = report.output_dir {
                println!("  ARTIFACTS {dir}");
            }
        }

        let suite_ok = report.trials.iter().all(|t| t.error.is_none());
        if !suite_ok {
            had_error = true;
        }
        suite_entries.push(serde_json::json!({
            "file": file_display,
            "ok": suite_ok,
            "report": report,
            "comparison": cmp,
        }));
    }

    if json_output {
        let payload = serde_json::json!({
            "schema_version": HEADLESS_SCHEMA_VERSION,
            "ok": !had_error,
            "suites": suite_entries,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
        );
    }

    rt.shutdown_timeout(Duration::from_millis(250));
    if had_error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn collect_test_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| format!("failed to read directory `{}`: {e}", dir.display()))?
            .filter_map(|e| e.ok().map(|de| de.path()))
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk_dir(&p, out)?;
            } else if p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("_test.star"))
            {
                out.push(p);
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            walk_dir(path, &mut files)?;
        } else {
            files.push(path.clone());
        }
    }
    Ok(files)
}

fn run_test(
    paths: &[PathBuf],
    export: Option<&str>,
    filter: Option<&str>,
    json_output: bool,
) -> ExitCode {
    let out_paint = Paint::stdout();
    let err_paint = Paint::stderr();

    let fail_test_early = |msg: String| -> ExitCode {
        eprintln!("{} {msg}", err_paint.red_bold("ERROR"));
        if json_output {
            let payload = serde_json::json!({
                "schema_version": HEADLESS_SCHEMA_VERSION,
                "ok": false,
                "passed": 0,
                "failed": 0,
                "error": msg,
                "suites": [],
            });
            println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        }
        ExitCode::from(1)
    };

    let files = match collect_test_files(paths) {
        Ok(f) => f,
        Err(msg) => {
            return fail_test_early(msg);
        }
    };
    if files.is_empty() {
        return fail_test_early("no `*_test.star` files found".to_owned());
    }

    let mut had_failure = false;
    let mut suite_entries: Vec<Value> = Vec::new();
    let mut total_passed = 0usize;
    let mut total_failed = 0usize;

    for file in &files {
        let file_display = file.display().to_string();
        let suite = match compile_test_suite_file(file, export) {
            Ok(s) => s,
            Err(err) => {
                had_failure = true;
                eprint_compile_error(file, &err, err_paint);
                let diagnostics = StructuredDiagnostic::from_compile_error(&file_display, &err);
                suite_entries.push(serde_json::json!({
                    "file": file_display,
                    "ok": false,
                    "error": err.to_string(),
                    "diagnostics": diagnostics,
                    "report": Value::Null,
                }));
                continue;
            }
        };
        let report = run_test_suite(&suite, filter);
        total_passed += report.passed;
        total_failed += report.failed;
        if !report.all_passed() {
            had_failure = true;
        }
        if !json_output {
            let suite_tag = out_paint.cyan_bold("SUITE");
            let passed_str = if report.passed > 0 {
                out_paint.green_bold(&format!("{} passed", report.passed))
            } else {
                format!("{} passed", report.passed)
            };
            let failed_str = if report.failed > 0 {
                out_paint.red_bold(&format!("{} failed", report.failed))
            } else {
                out_paint.dim(&format!("{} failed", report.failed))
            };
            let suite_ms = out_paint.dim(&format!("{}ms", report.duration_ms));
            println!(
                "{suite_tag} {} (machine `{}`, {passed_str}, {failed_str}, {suite_ms})",
                out_paint.bold(&file_display),
                report.machine_id,
            );
            for sc in &report.scenarios {
                let stats = out_paint.dim(&format!(
                    "({}ms, {} transitions)",
                    sc.duration_ms, sc.transitions
                ));
                if sc.passed {
                    println!("  {} {} {}", out_paint.green_bold("PASS"), sc.name, stats);
                } else {
                    println!(
                        "  {} {} {}",
                        out_paint.red_bold("FAIL"),
                        out_paint.bold(&sc.name),
                        stats
                    );
                    for fail in &sc.failures {
                        println!("       {} {fail}", out_paint.red_bold("-"));
                    }
                }
            }
        }
        let suite_ok = report.all_passed();
        suite_entries.push(serde_json::json!({
            "file": file_display,
            "ok": suite_ok,
            "report": report,
        }));
    }

    if json_output {
        let payload = serde_json::json!({
            "schema_version": HEADLESS_SCHEMA_VERSION,
            "ok": !had_failure,
            "passed": total_passed,
            "failed": total_failed,
            "suites": suite_entries,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
    } else {
        let summary_lbl = out_paint.bold("Summary:");
        let passed_str = if total_passed > 0 {
            out_paint.green_bold(&format!("{total_passed} passed"))
        } else {
            format!("{total_passed} passed")
        };
        let failed_str = if total_failed > 0 {
            out_paint.red_bold(&format!("{total_failed} failed"))
        } else {
            out_paint.dim(&format!("{total_failed} failed"))
        };
        println!("\n{summary_lbl} {passed_str}, {failed_str}");
    }

    if had_failure {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliOutputFormat {
    Human,
    Json,
    Markdown,
}

fn resolve_output_format(json: bool, format: Option<&str>) -> Result<CliOutputFormat, String> {
    match (json, format.map(|s| s.trim().to_ascii_lowercase()).as_deref()) {
        (true, None | Some("json")) => Ok(CliOutputFormat::Json),
        (true, Some(other)) => Err(format!("`--json` cannot be combined with `--format {other}`")),
        (false, None | Some("human")) => Ok(CliOutputFormat::Human),
        (false, Some("json")) => Ok(CliOutputFormat::Json),
        (false, Some("markdown" | "md")) => Ok(CliOutputFormat::Markdown),
        (false, Some(other)) => Err(format!(
            "unsupported `--format` `{other}` (expected `human`, `json`, or `markdown`)"
        )),
    }
}

fn format_schema_fields_inline(schema: &Value) -> Option<String> {
    let props = schema.get("properties").and_then(Value::as_object)?;
    if props.is_empty() {
        return None;
    }
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut parts = Vec::with_capacity(props.len());
    for (k, v) in props {
        let req_mark = if required.contains(k.as_str()) { "*" } else { "" };
        parts.push(format!("{k}{req_mark}: {}", starness_ir::format_starlark_type(v)));
    }
    Some(format!("{{ {} }}", parts.join(", ")))
}

fn validate_local_event_payload(
    ir: &starness_ir::MachineDef,
    event_type: &str,
    payload: &Value,
) -> Result<(), String> {
    if let Some(schema) = ir
        .schema
        .events
        .get(event_type)
        .and_then(|ev| ev.payload_schema.as_ref())
    {
        starness_ir::validate_event_payload_schema(&schema.json_schema, payload)
            .map_err(|msg| format!("invalid payload for event `{event_type}`: {msg}"))?;
    }
    Ok(())
}

fn local_matches_until(
    active_states: &[String],
    done: bool,
    has_autonomous: bool,
    until: &str,
) -> bool {
    if done {
        return true;
    }
    match until.trim().to_ascii_lowercase().as_str() {
        "" | "waiting" | "quiescent" => !has_autonomous,
        "final" | "done" | "completed" => false,
        target => active_states.iter().any(|s| {
            s.eq_ignore_ascii_case(target)
                || s.rsplit('.')
                    .next()
                    .is_some_and(|leaf| leaf.eq_ignore_ascii_case(target))
        }),
    }
}

pub(crate) fn format_countdown_ms(remaining_ms: i64) -> String {
    if remaining_ms <= 0 {
        return "due now".to_owned();
    }
    let secs = (remaining_ms + 999) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub(crate) fn event_payload_skeleton(schema: &Value) -> Option<String> {
    let props = schema.get("properties").and_then(Value::as_object)?;
    if props.is_empty() {
        return None;
    }
    let req: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let keys: Vec<&str> = if req.is_empty() {
        props.keys().take(2).map(String::as_str).collect()
    } else {
        req
    };
    let mut map = serde_json::Map::new();
    for key in keys {
        let sample = props.get(key).map_or_else(
            || Value::String(format!("<{key}>")),
            |p| {
                p.get("enum")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .cloned()
                    .unwrap_or_else(|| match starness_ir::format_starlark_type(p).as_str() {
                        "int" => Value::from(0),
                        "float" => Value::from(0.0),
                        "bool" => Value::from(false),
                        s if s.starts_with("list") => Value::Array(Vec::new()),
                        "dict" => Value::Object(serde_json::Map::new()),
                        _ => Value::String(format!("<{key}>")),
                    })
            },
        );
        map.insert(key.to_owned(), sample);
    }
    serde_json::to_string(&Value::Object(map)).ok()
}

fn build_local_next_commands(
    file_display: &str,
    accepted: &[starness_ir::AcceptedEventInfo],
    missing_secrets: &[String],
) -> Vec<String> {
    if !missing_secrets.is_empty() {
        let mut cmds: Vec<String> = missing_secrets
            .iter()
            .map(|s| format!("starness secrets set {s}"))
            .collect();
        cmds.push(format!("starness run {file_display}"));
        return cmds;
    }
    let mut cmds = Vec::new();
    for ev in accepted {
        if let Some(schema) = ev.payload_schema.as_ref()
            && let Some(skel) = event_payload_skeleton(schema)
            && let Ok(mut obj) = serde_json::from_str::<serde_json::Map<String, Value>>(&skel)
        {
            obj.insert("type".to_owned(), Value::String(ev.name.clone()));
            if let Ok(full) = serde_json::to_string(&Value::Object(obj)) {
                cmds.push(format!("starness run {file_display} -e '{full}'"));
                continue;
            }
        }
        cmds.push(format!("starness run {file_display} -e {}", ev.name));
    }
    if !accepted.is_empty() {
        cmds.push(format!("starness run -i {file_display}"));
    }
    cmds
}

fn format_local_run_markdown(result: &RunResult) -> String {
    let enriched = serde_json::json!({
        "status": if result.error_terminal { format!("{} (error terminal)", result.status) } else { result.status.clone() },
        "active_states": result.final_states,
        "accepted_events": result.accepted_events,
    });
    starness_runtime::render_instance_agent_markdown(&result.machine_id, "local", &enriched)
}

fn run_diagram(file: &Path, export: Option<&str>, format: &str) -> ExitCode {
    let compiled = match compile_starlark_file(file, export) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ERROR {}:\n{err}", file.display());
            return ExitCode::from(1);
        }
    };

    match format {
        "mermaid" => match render_mermaid(&compiled) {
            Ok(mermaid) => {
                println!("{mermaid}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("ERROR rendering diagram for {}:\n{err}", file.display());
                ExitCode::from(1)
            }
        },
        "json" | "graph" => {
            let graph = starness_ir::simplify_machine(&compiled.ir);
            match serde_json::to_string_pretty(&graph) {
                Ok(out) => {
                    println!("{out}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("ERROR serializing diagram graph for {}:\n{err}", file.display());
                    ExitCode::from(1)
                }
            }
        }
        other => {
            eprintln!("ERROR unsupported --format `{other}` (expected `mermaid` or `json`)");
            ExitCode::from(1)
        }
    }
}

fn run_inspect(
    file: &Path,
    export: Option<&str>,
    output_format: CliOutputFormat,
    no_diagram: bool,
) -> ExitCode {
    let compiled = match compile_starlark_file(file, export) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ERROR {}:\n{err}", file.display());
            return ExitCode::from(1);
        }
    };

    let mut inspection = inspect_compiled_chart(&compiled);
    if !no_diagram {
        match render_mermaid(&compiled) {
            Ok(mermaid) => inspection.mermaid = Some(mermaid),
            Err(err) => {
                eprintln!("ERROR rendering diagram for {}:\n{err}", file.display());
                return ExitCode::from(1);
            }
        }
        inspection.simplified_graph = Some(starness_ir::simplify_machine(&compiled.ir));
    }

    match output_format {
        CliOutputFormat::Json => match serde_json::to_string_pretty(&inspection) {
            Ok(rendered) => {
                println!("{rendered}");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("ERROR serializing inspection JSON: {err}");
                return ExitCode::from(1);
            }
        },
        CliOutputFormat::Markdown => {
            let summary = serde_json::to_value(&inspection).unwrap_or(Value::Null);
            print!(
                "{}",
                starness_runtime::render_machine_agent_markdown(&inspection.id, &summary)
            );
            return ExitCode::SUCCESS;
        }
        CliOutputFormat::Human => {}
    }

    println!(
        "Machine: {} (initial: {}, {} states, HITL: {})",
        inspection.id,
        inspection.initial,
        inspection.states.total,
        if inspection.has_human_in_the_loop {
            "yes"
        } else {
            "no"
        }
    );
    if let Some(ref desc) = inspection.description {
        println!("Description: {desc}");
    }
    if let Some(ref inp_schema) = inspection.input_schema
        && let Some(inline) = format_schema_fields_inline(inp_schema)
    {
        println!("Input schema: {inline}");
    }
    if !inspection.modules.is_empty() {
        println!("Modules: {}", inspection.modules.join(", "));
    }
    if inspection.capabilities.is_empty() {
        println!("Capabilities: none (pure statechart)");
    } else {
        println!("Capabilities:");
        for cap in &inspection.capabilities {
            let details = if cap.details.is_empty() {
                String::new()
            } else {
                format!(" ({})", cap.details.join(", "))
            };
            let svc = if cap.kind == "custom" {
                format!("custom:{}", cap.service)
            } else {
                cap.kind.clone()
            };
            println!("  - {svc}{details} [states: {}]", cap.states.join(", "));
        }
    }
    if !inspection.secrets.is_empty() || inspection.has_dynamic_secrets {
        println!("Secrets:");
        for sec in &inspection.secrets {
            let req_label = if sec.optional { "optional" } else { "required" };
            let status = match check_secret_availability(
                sec.source,
                &sec.name,
                &sec.service,
                Some(&inspection.id),
            ) {
                SecretAvailability::Available { via } => format!("OK ({via})"),
                SecretAvailability::Missing { hint } => {
                    if sec.optional {
                        "missing (optional)".to_owned()
                    } else {
                        format!("MISSING ({hint})")
                    }
                }
                SecretAvailability::KeychainUnavailable(reason) => {
                    if sec.optional {
                        format!("keychain unavailable ({reason}; optional)")
                    } else {
                        format!("KEYCHAIN UNAVAILABLE ({reason})")
                    }
                }
            };
            println!(
                "  - {} ({}, {}) — {status}",
                sec.name, sec.source, req_label
            );
        }
        if inspection.has_dynamic_secrets {
            println!("  - <dynamic secret(...) name detected; resolved at runtime>");
        }
    }
    if !inspection.accepted_events.is_empty() {
        let has_metadata = inspection
            .accepted_events
            .iter()
            .any(|e| e.payload_schema.is_some() || e.description.is_some());
        if has_metadata {
            println!("Events:");
            for ev in &inspection.accepted_events {
                let desc = ev
                    .description
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                let fields = ev
                    .payload_schema
                    .as_ref()
                    .and_then(format_schema_fields_inline)
                    .map(|s| format!(" {s}"))
                    .unwrap_or_default();
                println!("  - {}{desc}{fields}", ev.name);
            }
        } else {
            println!("Events: {}", inspection.events.join(", "));
        }
    }
    if let Some(obj) = inspection.context_defaults.as_object()
        && !obj.is_empty()
    {
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        println!("Context fields: {}", keys.join(", "));
    }
    if !inspection.terminal_outputs.is_empty() {
        println!("Terminal outputs:");
        for out in &inspection.terminal_outputs {
            println!("  - {} -> {}", out.state, out.record_type);
        }
    }
    if !inspection.child_statecharts.is_empty() {
        println!("Child statecharts:");
        for child in &inspection.child_statecharts {
            let inv_label = child
                .invoke_id
                .as_deref()
                .map(|id| format!(" (id: {id})"))
                .unwrap_or_default();
            let outs: Vec<String> = child
                .terminal_outputs
                .iter()
                .map(|o| format!("{}:{}", o.state, o.record_type))
                .collect();
            let out_summary = if outs.is_empty() {
                format!("final_states=[{}]", child.final_states.join(", "))
            } else {
                format!(
                    "final_states=[{}], outputs=[{}]",
                    child.final_states.join(", "),
                    outs.join(", ")
                )
            };
            println!(
                "  - state `{}`{} -> `{}` ({out_summary})",
                child.state, inv_label, child.chart_id
            );
        }
    }

    ExitCode::SUCCESS
}

fn print_run_result_json(res: &RunResult, compact: bool) {
    let serialized = if compact {
        serde_json::to_string(res)
    } else {
        serde_json::to_string_pretty(res)
    };
    println!("{}", serialized.unwrap_or_else(|_| "{}".to_owned()));
}

fn emit_local_stream_milestone(rec: &TraceRecord) {
    let should_emit = matches!(
        rec.event,
        TraceEvent::Started { .. }
            | TraceEvent::Transition { .. }
            | TraceEvent::ServiceStarted { .. }
            | TraceEvent::ServiceFinished { .. }
            | TraceEvent::UsageRecorded { .. }
            | TraceEvent::Error { .. }
            | TraceEvent::Stopped { .. }
    );
    if should_emit {
        println!("{}", rec.to_json_line());
    }
}

#[allow(clippy::too_many_arguments)]
fn run_execute(
    file: &Path,
    export: Option<&str>,
    input_override: Option<&str>,
    context_override: Option<&str>,
    force_async: bool,
    raw_events: &[String],
    events_stdin: bool,
    until: &str,
    timeout_ms: Option<u64>,
    interactive: bool,
    ui_path: Option<&Path>,
    trace_target: Option<&str>,
    atif_path: Option<&Path>,
    cli_budget: Option<starness_ir::BudgetOverride>,
    no_usage_summary: bool,
    skip_preflight: bool,
    output_format: CliOutputFormat,
    stream: bool,
) -> ExitCode {
    let run_started = Instant::now();
    let file_display = file.display().to_string();
    let structured_stdout = output_format != CliOutputFormat::Human;
    let json_output = output_format == CliOutputFormat::Json;
    if structured_stdout {
        HUMAN_TO_STDERR.store(true, Ordering::Relaxed);
    }
    let fail_early = |machine_id: &str, msg: String| -> ExitCode {
        eprintln!("ERROR {msg}");
        if json_output {
            print_run_result_json(
                &RunResult::from_error(machine_id, msg, duration_ms_u64(run_started.elapsed())),
                stream,
            );
        } else if output_format == CliOutputFormat::Markdown {
            let res =
                RunResult::from_error(machine_id, msg, duration_ms_u64(run_started.elapsed()));
            print!("{}", format_local_run_markdown(&res));
        }
        ExitCode::from(1)
    };

    if stream && !json_output {
        return fail_early("", "`--stream` requires `--json` (or `--format json`)".to_owned());
    }
    if input_override.is_some() && context_override.is_some() {
        return fail_early("", "cannot pass both `--input` and `--context`".to_owned());
    }
    if structured_stdout {
        if trace_target == Some("-") {
            return fail_early(
                "",
                "`--json` / `--format markdown` cannot be combined with `--trace -` (both write to stdout)"
                    .to_owned(),
            );
        }
        if interactive {
            return fail_early(
                "",
                "`--json` / `--format markdown` cannot be combined with `--interactive`"
                    .to_owned(),
            );
        }
    }

    let trace_out = match trace_target.map(open_trace_sink).transpose() {
        Ok(sink) => sink,
        Err(err) => {
            return fail_early("", format!("opening `--trace` output: {err}"));
        }
    };
    let mut compiled = match compile_starlark_file(file, export) {
        Ok(c) => c,
        Err(err) => {
            return fail_early("", format!("{}:\n{err}", file.display()));
        }
    };
    let machine_id = compiled.ir.id.clone();

    let ui_sheet = if let Some(path) = ui_path {
        let mut sheets = match load_ui_view_sheets(&[path.to_path_buf()]) {
            Ok(m) => m,
            Err(msg) => {
                return fail_early(&machine_id, msg);
            }
        };
        let Some((sheet_path, sheet)) = sheets.remove(&compiled.ir.id) else {
            return fail_early(
                &machine_id,
                format!(
                    "no UI view-sheet in `{}` matches machine `{}`",
                    path.display(),
                    compiled.ir.id
                ),
            );
        };
        if let Err(errs) = sheet.validate_against(&compiled.ir) {
            let joined = errs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            return fail_early(
                &machine_id,
                format!("invalid UI view-sheet `{}`: {joined}", sheet_path.display()),
            );
        }
        Some(sheet)
    } else {
        None
    };

    let launch_flag = if input_override.is_some() {
        "--input"
    } else {
        "--context"
    };
    let launch_raw = input_override.or(context_override);

    if !skip_preflight {
        let inspection = inspect_compiled_chart(&compiled);
        let gateway = is_ai_gateway_configured();
        let missing =
            check_required_secrets_with_gateway(&inspection.secrets, Some(&compiled.ir.id), gateway);
        if !missing.is_empty()
            && let Err(err) =
                preflight_check_chart_secrets(&inspection.secrets, Some(&compiled.ir.id), gateway)
        {
            let mut details = format!("{err:#}");
            details.push_str(
                "\nPass `--skip-preflight` to bypass this check if the secret is only used in an untaken branch.",
            );
            let missing_names: Vec<String> = missing.into_iter().map(|m| m.name).collect();
            let next_cmds = build_local_next_commands(&file_display, &[], &missing_names);
            eprintln!("ERROR {details}");
            let res = RunResult::from_missing_secrets(
                &machine_id,
                details,
                missing_names,
                next_cmds,
                duration_ms_u64(run_started.elapsed()),
            );
            if json_output {
                print_run_result_json(&res, stream);
            } else if output_format == CliOutputFormat::Markdown {
                print!("{}", format_local_run_markdown(&res));
            }
            return ExitCode::from(1);
        }
    }

    if compiled.context_init_callable.is_some() || compiled.input_record_type.is_some() {
        let raw_input: Option<Value> = match launch_raw {
            Some(patch_str) => match serde_json::from_str::<Value>(patch_str) {
                Ok(v @ Value::Object(_)) => Some(v),
                Ok(_) => {
                    return fail_early(
                        &machine_id,
                        format!("`{launch_flag}` must be a JSON object"),
                    );
                }
                Err(err) => {
                    return fail_early(&machine_id, format!("invalid `{launch_flag}` JSON: {err}"));
                }
            },
            None => None,
        };
        match starness_runtime::eval_initial_context_for_input(&compiled, raw_input.as_ref()) {
            Ok(ctx) => compiled.ir.context = ctx,
            Err(err) => {
                return fail_early(&machine_id, format!("{err:#}"));
            }
        }
    } else if let Some(patch_str) = launch_raw {
        match serde_json::from_str::<Value>(patch_str) {
            Ok(Value::Object(patch_map)) => match &mut compiled.ir.context {
                Value::Object(ctx_map) => {
                    for (k, v) in patch_map {
                        ctx_map.insert(k, v);
                    }
                }
                Value::Null => {
                    compiled.ir.context = Value::Object(patch_map);
                }
                _ => {
                    return fail_early(
                        &machine_id,
                        format!(
                            "cannot merge `{launch_flag}` JSON object into non-object initial context"
                        ),
                    );
                }
            },
            Ok(_) => {
                return fail_early(&machine_id, format!("`{launch_flag}` must be a JSON object"));
            }
            Err(err) => {
                return fail_early(&machine_id, format!("invalid `{launch_flag}` JSON: {err}"));
            }
        }
    }

    let mut action_names = HashSet::new();
    let mut service_names = HashSet::new();
    collect_actions_and_services(&compiled.ir.states, &mut action_names, &mut service_names);

    let uses_builtin_async = service_names.iter().any(|s| is_builtin_service(s));
    let uses_simulated_clock = raw_events
        .iter()
        .any(|e| e.trim().starts_with("after:"));
    let custom_until = !matches!(
        until.trim().to_ascii_lowercase().as_str(),
        "" | "waiting" | "quiescent"
    );

    if (force_async
        || events_stdin
        || interactive
        || uses_builtin_async
        || custom_until
        || timeout_ms.is_some())
        && !uses_simulated_clock
    {
        return run_execute_async(
            compiled,
            &file_display,
            action_names,
            service_names,
            raw_events,
            events_stdin,
            until,
            timeout_ms,
            interactive,
            ui_sheet,
            trace_out,
            atif_path,
            cli_budget,
            no_usage_summary,
            output_format,
            stream,
            run_started,
        );
    }

    run_execute_sync(
        compiled,
        &file_display,
        action_names,
        service_names,
        raw_events,
        trace_out,
        atif_path,
        cli_budget,
        no_usage_summary,
        output_format,
        stream,
        run_started,
    )
}

fn write_atif_file(
    path: &Path,
    records: &[TraceRecord],
    usage_report: &starness_runtime::UsageReport,
) {
    let atif = trace_records_to_atif(records, Some(usage_report), &AtifExportMeta::default());
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(&atif) {
        Ok(json) => {
            if let Err(err) = std::fs::write(path, json) {
                eprintln!("ERROR writing ATIF trajectory `{}`: {err}", path.display());
            }
        }
        Err(err) => {
            eprintln!("ERROR serializing ATIF trajectory: {err}");
        }
    }
}

/// When set, human-readable `run` output goes to stderr (stdout carries the JSONL trace).
static HUMAN_TO_STDERR: AtomicBool = AtomicBool::new(false);

/// Prints human-readable `run` output to stdout, or stderr while `--trace -` owns stdout.
macro_rules! say {
    ($($arg:tt)*) => {
        if HUMAN_TO_STDERR.load(Ordering::Relaxed) {
            eprintln!($($arg)*);
        } else {
            println!($($arg)*);
        }
    };
}

fn print_human_boundary_footer(result: &RunResult, file_display: &str) {
    if !result.active_state_descriptions.is_empty() {
        for (sid, desc) in &result.active_state_descriptions {
            say!("State `{sid}`: {desc}");
        }
    }
    if let Some(wake_ms) = result.next_wake_at_epoch_ms {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        say!(
            "Timer    : resumes in {} ({wake_ms} epoch ms)",
            format_countdown_ms(wake_ms - now_ms)
        );
    }
    if !result.accepted_events.is_empty() {
        say!("Accepted events:");
        for ev in &result.accepted_events {
            let desc = ev
                .description
                .as_deref()
                .map(|d| format!(" ({d})"))
                .unwrap_or_default();
            let fields = ev
                .payload_schema
                .as_ref()
                .and_then(format_schema_fields_inline)
                .map(|s| format!(" {s}"))
                .unwrap_or_default();
            say!("  - {}{desc}{fields}", ev.name);
        }
        let next =
            build_local_next_commands(file_display, &result.accepted_events, &result.missing_secrets);
        if !next.is_empty() {
            say!("Next:");
            for cmd in next {
                say!("  {cmd}");
            }
        }
    }
}

type TraceSink = Box<dyn Write + Send>;

fn open_trace_sink(target: &str) -> std::io::Result<TraceSink> {
    if target == "-" {
        HUMAN_TO_STDERR.store(true, Ordering::Relaxed);
        Ok(Box::new(std::io::stdout()))
    } else {
        Ok(Box::new(std::io::BufWriter::new(std::fs::File::create(target)?)))
    }
}

/// Drains `rx` on a dedicated thread, writing one JSON line per record (flushed per line so
/// `tail -f` / piping into another tool sees records live). Ends when the hub is closed.
fn spawn_trace_writer(
    mut rx: TraceReceiver,
    mut sink: TraceSink,
) -> std::thread::JoinHandle<std::io::Result<()>> {
    std::thread::spawn(move || {
        while let Some(record) = rx.blocking_recv() {
            writeln!(sink, "{}", record.to_json_line())?;
            sink.flush()?;
        }
        sink.flush()
    })
}

fn finish_trace_writer(writer: Option<std::thread::JoinHandle<std::io::Result<()>>>) {
    if let Some(handle) = writer {
        match handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => eprintln!("ERROR writing trace: {err}"),
            Err(_) => eprintln!("ERROR trace writer thread panicked"),
        }
    }
}

fn build_cli_callbacks(
    action_names: HashSet<String>,
    service_names: HashSet<String>,
    include_builtins: bool,
) -> HostCallbacks {
    let mut callbacks = if include_builtins {
        HostCallbacks::with_builtins()
    } else {
        HostCallbacks::new()
    };

    let mut sorted_actions: Vec<String> = action_names.into_iter().collect();
    sorted_actions.sort();
    for action_name in sorted_actions {
        let label = action_name.clone();
        callbacks = callbacks.on_action(action_name, move |_ctx, ev| {
            say!("  -> action `{label}` invoked (on `{}`)", ev.event_type);
            Ok(())
        });
    }

    let mut sorted_services: Vec<String> = service_names.into_iter().collect();
    sorted_services.sort();
    for service_name in sorted_services {
        if include_builtins && is_builtin_service(&service_name) {
            continue;
        }
        let label = service_name.clone();
        callbacks = callbacks.on_sync_service(service_name, move |_exec, _ctx, input| {
            say!("  -> service `{label}` invoked (input={input})");
            Ok(serde_json::json!({}))
        });
    }

    callbacks
}

#[allow(clippy::too_many_arguments)]
fn run_execute_async(
    compiled: CompiledChart,
    file_display: &str,
    action_names: HashSet<String>,
    service_names: HashSet<String>,
    raw_events: &[String],
    events_stdin: bool,
    until: &str,
    timeout_ms: Option<u64>,
    interactive: bool,
    ui_sheet: Option<UiViewSheet>,
    trace_out: Option<TraceSink>,
    atif_path: Option<&Path>,
    cli_budget: Option<starness_ir::BudgetOverride>,
    no_usage_summary: bool,
    output_format: CliOutputFormat,
    stream: bool,
    run_started: Instant,
) -> ExitCode {
    let json_output = output_format == CliOutputFormat::Json;
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            let msg = format!("building Tokio runtime: {err}");
            eprintln!("ERROR {msg}");
            if json_output {
                print_run_result_json(
                    &RunResult::from_error(
                        &compiled.ir.id,
                        msg,
                        duration_ms_u64(run_started.elapsed()),
                    ),
                    stream,
                );
            }
            return ExitCode::from(1);
        }
    };

    let code = rt.block_on(async move {
        let mut callbacks = build_cli_callbacks(action_names, service_names, true);
        if let Some(budget) = cli_budget {
            callbacks = callbacks.with_budget_override(budget);
        }
        let actor = match StarnessActor::spawn(&compiled, callbacks) {
            Ok(a) => a,
            Err(err) => {
                let msg = format!("starting `{}`: {err}", compiled.ir.id);
                eprintln!("ERROR {msg}");
                if json_output {
                    print_run_result_json(
                        &RunResult::from_error(
                            &compiled.ir.id,
                            msg,
                            duration_ms_u64(run_started.elapsed()),
                        ),
                        stream,
                    );
                }
                return ExitCode::from(1);
            }
        };
        let trace_writer = trace_out.map(|sink| spawn_trace_writer(actor.subscribe_traces(), sink));
        let use_fullscreen_tui = interactive
            && raw_events.is_empty()
            && !events_stdin
            && !HUMAN_TO_STDERR.load(Ordering::Relaxed)
            && std::io::stdin().is_terminal()
            && std::io::stdout().is_terminal();
        let drive_res: Result<(), (ExitCode, String)> = if use_fullscreen_tui {
            match tui_ratatui::run_ratatui_app(&compiled, ui_sheet, &actor).await {
                Ok(c) if c == ExitCode::SUCCESS => Ok(()),
                Ok(c) => Err((c, "Ratatui TUI exited with error".to_owned())),
                Err(err) => {
                    let msg = format!("running Ratatui TUI: {err:#}");
                    eprintln!("ERROR {msg}");
                    Err((ExitCode::from(1), msg))
                }
            }
        } else {
            drive_async(
                &compiled,
                &actor,
                raw_events,
                events_stdin,
                until,
                timeout_ms,
                interactive,
                ui_sheet.as_ref(),
                stream && json_output,
            )
            .await
        };
        let (mut code, mut run_error) = match drive_res {
            Ok(()) => (ExitCode::SUCCESS, None),
            Err((exit_code, msg)) => (exit_code, Some(msg)),
        };
        let view = actor.subscribe().borrow().clone();
        if run_error.is_none()
            && let Some(err) = view.error()
        {
            run_error = Some(err.to_owned());
        }
        let final_states = actor.active_states();
        let done = actor.is_done();
        let next_wake_at_epoch_ms = if done {
            None
        } else {
            actor
                .snapshot()
                .await
                .ok()
                .and_then(|s| s.next_wake_at_epoch_ms())
        };
        let output = match actor.resolved_output().await {
            Ok(val) => val,
            Err(err) => {
                if run_error.is_none() {
                    run_error = Some(err.to_string());
                }
                actor.output()
            }
        };
        let context = actor.context().await.unwrap_or(Value::Null);
        let usage_report = actor.usage_report();
        actor.stop().await;
        let hub = actor.trace_hub();
        hub.close();
        let records = hub.history();
        if let Some(atif_out) = atif_path {
            write_atif_file(atif_out, &records, &usage_report);
        }
        tokio::task::spawn_blocking(move || finish_trace_writer(trace_writer))
            .await
            .ok();
        let ok = run_error.is_none() && view.status() != starness_runtime::engine::MachineStatus::Error;
        if !ok && code == ExitCode::SUCCESS {
            code = ExitCode::from(1);
        }
        let status_enum = if !ok {
            starness_runtime::engine::MachineStatus::Error
        } else {
            view.status()
        };
        let error_terminal = !ok || starness_ir::is_error_terminal_state(&final_states);
        let accepted_events = if done || !ok {
            Vec::new()
        } else {
            compiled.ir.accepted_events_for_active_states(&final_states)
        };
        let active_state_descriptions = compiled.ir.active_state_descriptions(&final_states);
        let next_commands = build_local_next_commands(file_display, &accepted_events, &[]);
        let result = RunResult {
            schema_version: HEADLESS_SCHEMA_VERSION,
            ok,
            machine_id: compiled.ir.id.clone(),
            status: status_enum.as_str().to_owned(),
            done,
            final_states,
            output,
            context,
            error: run_error,
            usage: usage_report,
            duration_ms: duration_ms_u64(run_started.elapsed()),
            transitions: count_transitions(&records),
            accepted_events,
            active_state_descriptions,
            next_wake_at_epoch_ms,
            error_terminal,
            missing_secrets: Vec::new(),
            next_commands,
        };
        match output_format {
            CliOutputFormat::Json => print_run_result_json(&result, stream),
            CliOutputFormat::Markdown => print!("{}", format_local_run_markdown(&result)),
            CliOutputFormat::Human => {
                if !use_fullscreen_tui {
                    print_human_boundary_footer(&result, file_display);
                }
                if !no_usage_summary {
                    let summary = starness_runtime::format_usage_summary(&result.usage);
                    if !summary.is_empty() {
                        say!("\n{summary}");
                    }
                }
            }
        }
        code
    });
    rt.shutdown_timeout(Duration::from_millis(250));
    code
}

/// Spawns a detached OS thread reading lines from `stdin` so an open TTY/pipe never blocks Tokio shutdown.
fn spawn_stdin_line_reader() -> tokio::sync::mpsc::UnboundedReceiver<std::io::Result<String>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_owned()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}... ({count} chars)")
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

fn summarize_service_output(kind: &str, output: &Value) -> String {
    let Some(obj) = output.as_object() else {
        return truncate_preview(&output.to_string(), 200);
    };
    match kind {
        "decide" => {
            if let Some(answers) = obj.get("answers").and_then(Value::as_object) {
                let mut parts = Vec::with_capacity(answers.len());
                for (q, ans) in answers {
                    let refused = ans.get("refused").and_then(Value::as_bool).unwrap_or(false);
                    if refused {
                        parts.push(format!("{q}=REFUSED"));
                    } else {
                        let val = ans
                            .get("selected")
                            .or_else(|| ans.get("level"))
                            .or_else(|| ans.get("answer"))
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_else(|| "?".to_owned());
                        if let Some(p) = ans.get("prob").and_then(Value::as_f64) {
                            parts.push(format!("{q}={val} (p={p:.2})"));
                        } else {
                            parts.push(format!("{q}={val}"));
                        }
                    }
                }
                return parts.join(", ");
            }
            truncate_preview(&output.to_string(), 240)
        }
        "llm" => {
            let mut parts = Vec::new();
            if let Some(text) = obj
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(truncate_preview(text, 600));
            } else if let Some(structured) = obj.get("structured").filter(|v| !v.is_null()) {
                parts.push(truncate_preview(&structured.to_string(), 400));
            }
            if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array)
                && !calls.is_empty()
            {
                let names: Vec<&str> = calls
                    .iter()
                    .filter_map(|c| c.get("name").and_then(Value::as_str))
                    .collect();
                parts.push(format!("tool_calls=[{}]", names.join(", ")));
            }
            if parts.is_empty() {
                "ok".to_owned()
            } else {
                parts.join(" | ")
            }
        }
        "acp" => {
            let mut parts = Vec::new();
            if let Some(arts) = obj.get("artifacts").and_then(Value::as_object)
                && !arts.is_empty()
            {
                let keys: Vec<&str> = arts.keys().map(String::as_str).collect();
                parts.push(format!("artifacts=[{}]", keys.join(", ")));
            }
            if let Some(text) = obj
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(truncate_preview(text, 600));
            }
            if parts.is_empty() {
                "ok".to_owned()
            } else {
                parts.join(" | ")
            }
        }
        "exec" => {
            let code = obj.get("code").and_then(Value::as_i64).unwrap_or(0);
            let preview = obj
                .get("stdout")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    obj.get("stderr")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            match preview {
                Some(p) => format!("exit={code} | {}", truncate_preview(p, 200)),
                None => format!("exit={code}"),
            }
        }
        "http" => {
            let status = obj.get("status").and_then(Value::as_u64).unwrap_or(0);
            format!("status={status}")
        }
        "mcp" => {
            let is_err = obj.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            if let Some(text) = obj
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let prefix = if is_err { "is_error=true | " } else { "" };
                format!("{prefix}{}", truncate_preview(text, 240))
            } else if is_err {
                "is_error=true".to_owned()
            } else {
                "ok".to_owned()
            }
        }
        "batch" => {
            let ok_count = obj.get("ok_count").and_then(Value::as_u64).unwrap_or(0);
            let err_count = obj.get("error_count").and_then(Value::as_u64).unwrap_or(0);
            let total = ok_count + err_count;
            if err_count > 0 {
                format!("ok={ok_count}/{total}, errors={err_count}")
            } else {
                format!("ok={ok_count}/{total}")
            }
        }
        _ => truncate_preview(&output.to_string(), 200),
    }
}

fn print_service_finished_record(rec: &TraceRecord) {
    if let TraceEvent::ServiceFinished {
        state,
        src,
        ok,
        output,
        error,
        duration_ms,
        ..
    } = &rec.event
    {
        let kind = starness_ir::BuiltinService::from_service_name(src)
            .map(starness_ir::BuiltinService::display_kind)
            .unwrap_or(src.as_str());
        let dur = format_duration_ms(*duration_ms);
        if *ok {
            let summary = output
                .as_ref()
                .map(|o| summarize_service_output(kind, o))
                .unwrap_or_else(|| "ok".to_owned());
            say!("[{kind}] {state} ({dur}) -> {summary}");
        } else {
            let err_msg = error
                .as_deref()
                .map(|e| truncate_preview(e, 300))
                .unwrap_or_else(|| "failed".to_owned());
            say!("[{kind}] {state} ({dur}) ERROR -> {err_msg}");
        }
    }
}

fn drain_service_finished(trace_rx: &mut TraceReceiver, stream_ndjson: bool) {
    for rec in trace_rx.drain() {
        if stream_ndjson {
            emit_local_stream_milestone(&rec);
        }
        print_service_finished_record(&rec);
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_async(
    compiled: &CompiledChart,
    actor: &StarnessActor,
    raw_events: &[String],
    events_stdin: bool,
    until: &str,
    timeout_ms: Option<u64>,
    interactive: bool,
    ui_sheet: Option<&UiViewSheet>,
    stream_ndjson: bool,
) -> Result<(), (ExitCode, String)> {
    let mut trace_rx = actor.subscribe_traces();
    let deadline = timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    let init_ctx = actor.context().await.unwrap_or(Value::Null);
    say!(
        "[init] machine=`{}` active={:?} context={}",
        compiled.ir.id,
        actor.active_states(),
        init_ctx
    );
    drain_service_finished(&mut trace_rx, stream_ndjson);

    let mut step_num: usize = 0;
    for raw in raw_events {
        step_num += 1;
        if let Some(ms_str) = raw.trim().strip_prefix("sleep:") {
            let ms: u64 = match ms_str.trim().parse() {
                Ok(v) => v,
                Err(err) => {
                    let msg = format!("parsing `sleep:{ms_str}` in event #{step_num}: {err}");
                    eprintln!("ERROR {msg}");
                    return Err((ExitCode::from(1), msg));
                }
            };
            tokio::time::sleep(Duration::from_millis(ms)).await;
            continue;
        }

        let (event_type, payload) = match parse_cli_event(raw) {
            Ok(pair) => pair,
            Err(err) => {
                let msg = format!("parsing event #{step_num}: {err}");
                eprintln!("ERROR {msg}");
                return Err((ExitCode::from(1), msg));
            }
        };
        if let Err(msg) = validate_local_event_payload(&compiled.ir, &event_type, &payload) {
            eprintln!("ERROR {msg}");
            return Err((ExitCode::from(1), msg));
        }

        let res = if payload.is_null() {
            actor.send(&event_type).await
        } else {
            actor.send_with_payload(&event_type, payload).await
        };
        if let Err(err) = res {
            let msg = format!("dispatching `{event_type}`: {err}");
            eprintln!("ERROR {msg}");
            return Err((ExitCode::from(1), msg));
        }

        let ctx = actor.context().await.unwrap_or(Value::Null);
        say!(
            "[step {}] event=`{}` active={:?} done={} output={} context={}",
            step_num,
            event_type,
            actor.active_states(),
            actor.is_done(),
            actor.resolved_output().await.unwrap_or_else(|_| actor.output()),
            ctx
        );
    }

    if !actor.is_done() {
        let mut rx = actor.subscribe();
        let mut stdin_rx = events_stdin.then(spawn_stdin_line_reader);
        let mut stdin_open = events_stdin;
        let mut prev_states = actor.active_states();

        loop {
            drain_service_finished(&mut trace_rx, stream_ndjson);
            let view = rx.borrow_and_update().clone();
            let current_states = actor.active_states();
            if current_states != prev_states {
                say!(
                    "[transition] machine=`{}` active={:?}",
                    compiled.ir.id, current_states
                );
                prev_states = current_states.clone();
            }
            if let Some(err) = view.error() {
                let msg = format!("executing `{}`: {err}", compiled.ir.id);
                eprintln!("ERROR {msg}");
                return Err((ExitCode::from(1), msg));
            }
            if view.status() != starness_runtime::engine::MachineStatus::Running {
                break;
            }
            let has_autonomous = active_states_have_autonomous_work(&compiled.ir, &current_states);
            if !interactive
                && !stdin_open
                && local_matches_until(&current_states, actor.is_done(), has_autonomous, until)
            {
                break;
            }
            if !has_autonomous && interactive {
                let ctx = actor.context().await.unwrap_or(Value::Null);
                let ir_clone = compiled.ir.clone();
                let ui_clone = ui_sheet.cloned();
                let states_clone = current_states.clone();
                let use_stderr = HUMAN_TO_STDERR.load(Ordering::Relaxed);
                let decision = tokio::task::spawn_blocking(move || {
                    let stdin = std::io::stdin();
                    let mut locked_in = stdin.lock();
                    if use_stderr {
                        let stderr = std::io::stderr();
                        let mut locked_out = stderr.lock();
                        tui::prompt_interactive_event(
                            &ir_clone,
                            ui_clone.as_ref(),
                            &states_clone,
                            &ctx,
                            &mut locked_in,
                            &mut locked_out,
                        )
                    } else {
                        let stdout = std::io::stdout();
                        let mut locked_out = stdout.lock();
                        tui::prompt_interactive_event(
                            &ir_clone,
                            ui_clone.as_ref(),
                            &states_clone,
                            &ctx,
                            &mut locked_in,
                            &mut locked_out,
                        )
                    }
                })
                .await;

                match decision {
                    Ok(Ok(tui::InteractiveDecision::Dispatch {
                        event_type,
                        payload,
                    })) => {
                        step_num += 1;
                        let res = if payload.is_null() {
                            actor.send(&event_type).await
                        } else {
                            actor.send_with_payload(&event_type, payload).await
                        };
                        if let Err(err) = res {
                            let msg = format!("dispatching interactive event `{event_type}`: {err}");
                            eprintln!("ERROR {msg}");
                            return Err((ExitCode::from(1), msg));
                        }
                        let ctx = actor.context().await.unwrap_or(Value::Null);
                        prev_states = actor.active_states();
                        say!(
                            "[tui {}] event=`{}` active={:?} done={} output={} context={}",
                            step_num,
                            event_type,
                            prev_states,
                            actor.is_done(),
                            actor.resolved_output().await.unwrap_or_else(|_| actor.output()),
                            ctx
                        );
                        if actor.is_done() {
                            break;
                        }
                        continue;
                    }
                    Ok(Ok(tui::InteractiveDecision::Quit)) => break,
                    Ok(Err(err)) => {
                        let msg = format!("in interactive TUI: {err:#}");
                        eprintln!("ERROR {msg}");
                        return Err((ExitCode::from(1), msg));
                    }
                    Err(err) => {
                        let msg = format!("interactive TUI task panicked: {err}");
                        eprintln!("ERROR {msg}");
                        return Err((ExitCode::from(1), msg));
                    }
                }
            }
            if !stdin_open && !has_autonomous {
                break;
            }

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    let msg = format!("interrupted (Ctrl-C); stopped `{}`", compiled.ir.id);
                    eprintln!("\nInterrupted (Ctrl-C); stopping `{}`...", compiled.ir.id);
                    return Err((ExitCode::from(130), msg));
                }
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending().await,
                    }
                }, if deadline.is_some() => {
                    let ms = timeout_ms.unwrap_or(0);
                    let msg = format!(
                        "timed out after {ms}ms waiting for `--until {until}` in `{}` (active={:?})",
                        compiled.ir.id,
                        actor.active_states()
                    );
                    eprintln!("ERROR {msg}");
                    return Err((ExitCode::from(1), msg));
                }
                maybe_trace = trace_rx.recv() => {
                    if let Some(rec) = maybe_trace {
                        if stream_ndjson {
                            emit_local_stream_milestone(&rec);
                        }
                        print_service_finished_record(&rec);
                    }
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                maybe_line = async {
                    match &mut stdin_rx {
                        Some(ch) => ch.recv().await,
                        None => std::future::pending().await,
                    }
                }, if stdin_open => {
                    match maybe_line {
                        Some(Ok(line)) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() || trimmed.starts_with('#') {
                                continue;
                            }
                            if let Some(ms_str) = trimmed.strip_prefix("sleep:") {
                                match ms_str.trim().parse::<u64>() {
                                    Ok(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                                    Err(err) => eprintln!("WARN ignoring invalid `sleep:{ms_str}` on stdin: {err}"),
                                }
                                continue;
                            }
                            let (event_type, payload) = match parse_cli_event(trimmed) {
                                Ok(pair) => pair,
                                Err(err) => {
                                    eprintln!("WARN ignoring invalid stdin event `{trimmed}`: {err}");
                                    continue;
                                }
                            };
                            if let Err(msg) = validate_local_event_payload(&compiled.ir, &event_type, &payload) {
                                eprintln!("ERROR {msg}");
                                return Err((ExitCode::from(1), msg));
                            }
                            step_num += 1;
                            let res = if payload.is_null() {
                                actor.send(&event_type).await
                            } else {
                                actor.send_with_payload(&event_type, payload).await
                            };
                            if let Err(err) = res {
                                let msg = format!("dispatching stdin event `{event_type}`: {err}");
                                eprintln!("ERROR {msg}");
                                return Err((ExitCode::from(1), msg));
                            }
                            let ctx = actor.context().await.unwrap_or(Value::Null);
                            prev_states = actor.active_states();
                            say!(
                                "[stdin {}] event=`{}` active={:?} done={} output={} context={}",
                                step_num,
                                event_type,
                                prev_states,
                                actor.is_done(),
                                actor.resolved_output().await.unwrap_or_else(|_| actor.output()),
                                ctx
                            );
                            if actor.is_done() {
                                break;
                            }
                        }
                        Some(Err(err)) => {
                            eprintln!("ERROR reading stdin event stream: {err}");
                            stdin_open = false;
                            stdin_rx = None;
                        }
                        None => {
                            stdin_open = false;
                            stdin_rx = None;
                        }
                    }
                }
            }
        }
    }

    drain_service_finished(&mut trace_rx, stream_ndjson);
    let final_ctx = actor.context().await.unwrap_or(Value::Null);
    say!(
        "[done] machine=`{}` active={:?} done={} output={} context={}",
        compiled.ir.id,
        actor.active_states(),
        actor.is_done(),
        actor.resolved_output().await.unwrap_or_else(|_| actor.output()),
        final_ctx
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_execute_sync(
    compiled: CompiledChart,
    file_display: &str,
    action_names: HashSet<String>,
    service_names: HashSet<String>,
    raw_events: &[String],
    trace_out: Option<TraceSink>,
    atif_path: Option<&Path>,
    cli_budget: Option<starness_ir::BudgetOverride>,
    no_usage_summary: bool,
    output_format: CliOutputFormat,
    stream: bool,
    run_started: Instant,
) -> ExitCode {
    let json_output = output_format == CliOutputFormat::Json;
    let mut callbacks = build_cli_callbacks(action_names, service_names, false);
    if let Some(budget) = cli_budget {
        callbacks = callbacks.with_budget_override(budget);
    }

    let mut runner = match StarnessSyncRunner::start(&compiled, callbacks) {
        Ok(r) => r,
        Err(err) => {
            let msg = format!("starting `{}`: {err}", compiled.ir.id);
            eprintln!("ERROR {msg}");
            if json_output {
                print_run_result_json(
                    &RunResult::from_error(
                        &compiled.ir.id,
                        msg,
                        duration_ms_u64(run_started.elapsed()),
                    ),
                    stream,
                );
            } else if output_format == CliOutputFormat::Markdown {
                let res = RunResult::from_error(
                    &compiled.ir.id,
                    msg,
                    duration_ms_u64(run_started.elapsed()),
                );
                print!("{}", format_local_run_markdown(&res));
            }
            return ExitCode::from(1);
        }
    };
    let trace_writer = trace_out.map(|sink| spawn_trace_writer(runner.subscribe_traces(), sink));
    let (mut code, mut run_error) = match drive_sync(&compiled, &mut runner, raw_events) {
        Ok(()) => (ExitCode::SUCCESS, None),
        Err((exit_code, msg)) => (exit_code, Some(msg)),
    };
    let final_states = runner.active_states();
    let done = runner.is_done();
    let next_wake_at_epoch_ms = if done {
        None
    } else {
        runner.snapshot().next_wake_at_epoch_ms()
    };
    let output = match runner.resolved_output() {
        Ok(val) => val,
        Err(err) => {
            if run_error.is_none() {
                run_error = Some(err.to_string());
            }
            runner.output().clone()
        }
    };
    let context = runner.context().clone();
    let status = runner.status();
    if run_error.is_none() && status == starness_runtime::engine::MachineStatus::Error {
        run_error = Some(
            runner
                .error()
                .unwrap_or("machine entered error state")
                .to_owned(),
        );
    }
    let usage_report = runner.usage_report();
    let hub = runner.trace_hub();
    hub.close();
    let records = hub.history();
    if stream && json_output {
        for rec in &records {
            emit_local_stream_milestone(rec);
        }
    }
    if let Some(atif_out) = atif_path {
        write_atif_file(atif_out, &records, &usage_report);
    }
    drop(runner);
    finish_trace_writer(trace_writer);
    let ok = run_error.is_none() && status != starness_runtime::engine::MachineStatus::Error;
    if !ok && code == ExitCode::SUCCESS {
        code = ExitCode::from(1);
    }
    let status_enum = if !ok {
        starness_runtime::engine::MachineStatus::Error
    } else {
        status
    };
    let error_terminal = !ok || starness_ir::is_error_terminal_state(&final_states);
    let accepted_events = if done || !ok {
        Vec::new()
    } else {
        compiled.ir.accepted_events_for_active_states(&final_states)
    };
    let active_state_descriptions = compiled.ir.active_state_descriptions(&final_states);
    let next_commands = build_local_next_commands(file_display, &accepted_events, &[]);
    let result = RunResult {
        schema_version: HEADLESS_SCHEMA_VERSION,
        ok,
        machine_id: compiled.ir.id.clone(),
        status: status_enum.as_str().to_owned(),
        done,
        final_states,
        output,
        context,
        error: run_error,
        usage: usage_report,
        duration_ms: duration_ms_u64(run_started.elapsed()),
        transitions: count_transitions(&records),
        accepted_events,
        active_state_descriptions,
        next_wake_at_epoch_ms,
        error_terminal,
        missing_secrets: Vec::new(),
        next_commands,
    };
    match output_format {
        CliOutputFormat::Json => print_run_result_json(&result, stream),
        CliOutputFormat::Markdown => print!("{}", format_local_run_markdown(&result)),
        CliOutputFormat::Human => {
            print_human_boundary_footer(&result, file_display);
            if !no_usage_summary {
                let summary = starness_runtime::format_usage_summary(&result.usage);
                if !summary.is_empty() {
                    say!("\n{summary}");
                }
            }
        }
    }
    code
}

fn drive_sync(
    compiled: &CompiledChart,
    runner: &mut StarnessSyncRunner,
    raw_events: &[String],
) -> Result<(), (ExitCode, String)> {

    say!(
        "[init] machine=`{}` active={:?} context={}",
        compiled.ir.id,
        runner.active_states(),
        runner.context()
    );

    for (idx, raw) in raw_events.iter().enumerate() {
        if let Some(ms_str) = raw.trim().strip_prefix("after:") {
            let ms: f64 = match ms_str.trim().parse() {
                Ok(v) => v,
                Err(err) => {
                    let msg = format!("parsing timer advance `after:{ms_str}`: {err}");
                    eprintln!("ERROR {msg}");
                    return Err((ExitCode::from(1), msg));
                }
            };
            if let Err(err) = runner.advance_ms(ms) {
                let msg = format!("advancing clock by {ms}ms: {err}");
                eprintln!("ERROR {msg}");
                return Err((ExitCode::from(1), msg));
            }
            say!(
                "[step {}] clock=+{ms}ms active={:?} done={} context={}",
                idx + 1,
                runner.active_states(),
                runner.is_done(),
                runner.context()
            );
            continue;
        }

        let (event_type, payload) = match parse_cli_event(raw) {
            Ok(pair) => pair,
            Err(err) => {
                let msg = format!("parsing event #{}: {err}", idx + 1);
                eprintln!("ERROR {msg}");
                return Err((ExitCode::from(1), msg));
            }
        };
        if let Err(msg) = validate_local_event_payload(&compiled.ir, &event_type, &payload) {
            eprintln!("ERROR {msg}");
            return Err((ExitCode::from(1), msg));
        }

        let send_res = if payload.is_null() {
            runner.send(&event_type)
        } else {
            runner.send_with_payload(&event_type, payload.clone())
        };

        if let Err(err) = send_res {
            let msg = format!("dispatching `{event_type}`: {err}");
            eprintln!("ERROR {msg}");
            return Err((ExitCode::from(1), msg));
        }

        say!(
            "[step {}] event=`{}` active={:?} tags={:?} done={} output={} context={}",
            idx + 1,
            event_type,
            runner.active_states(),
            runner.active_tags(),
            runner.is_done(),
            runner.resolved_output().unwrap_or_else(|_| runner.output().clone()),
            runner.context()
        );
        for emitted in runner.take_emitted() {
            say!("  -> emitted {emitted}");
        }
    }

    if raw_events.is_empty() && runner.is_done() {
        say!(
            "[done] machine=`{}` active={:?} done={} output={} context={}",
            compiled.ir.id,
            runner.active_states(),
            runner.is_done(),
            runner
                .resolved_output()
                .unwrap_or_else(|_| runner.output().clone()),
            runner.context()
        );
    }

    Ok(())
}

fn collect_star_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for p in paths {
        if p.is_dir() {
            let entries = std::fs::read_dir(p)
                .map_err(|e| format!("failed reading directory `{}`: {e}", p.display()))?;
            let mut dir_files: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|child| {
                    child.is_file() && child.extension().and_then(|s| s.to_str()) == Some("star")
                })
                .collect();
            dir_files.sort();
            if dir_files.is_empty() {
                return Err(format!(
                    "no `.star` files found in directory `{}`",
                    p.display()
                ));
            }
            files.extend(dir_files);
        } else {
            files.push(p.clone());
        }
    }
    Ok(files)
}

#[allow(clippy::too_many_arguments)]
fn run_serve(
    paths: &[PathBuf],
    export: Option<&str>,
    ui_paths: &[PathBuf],
    bind: &str,
    db: &str,
    default_budget: Option<starness_ir::BudgetOverride>,
    auth_token: Option<secrecy::SecretString>,
    insecure_no_auth: bool,
    cors_allowed_origins: Vec<String>,
    allow_purge: bool,
) -> ExitCode {
    let star_files = match collect_star_files(paths) {
        Ok(list) => list,
        Err(msg) => {
            eprintln!("ERROR {msg}");
            return ExitCode::from(1);
        }
    };
    let mut ui_sheets = match load_ui_view_sheets(ui_paths) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("ERROR {msg}");
            return ExitCode::from(1);
        }
    };

    let mut definitions = Vec::with_capacity(star_files.len());
    let mut machine_ids = Vec::with_capacity(star_files.len());
    let mut seen_ids = HashSet::new();

    for file in &star_files {
        let compiled = match compile_starlark_file(file, export) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("ERROR {}:\n{err}", file.display());
                return ExitCode::from(1);
            }
        };
        if !seen_ids.insert(compiled.ir.id.clone()) {
            eprintln!(
                "ERROR duplicate machine id `{}` in `{}`",
                compiled.ir.id,
                file.display()
            );
            return ExitCode::from(1);
        }
        let ui_sheet = ui_sheets.remove(&compiled.ir.id).map(|(_, s)| s);
        let mut action_names = HashSet::new();
        let mut service_names = HashSet::new();
        collect_actions_and_services(&compiled.ir.states, &mut action_names, &mut service_names);
        let callbacks = build_cli_callbacks(action_names, service_names, true);
        machine_ids.push(compiled.ir.id.clone());
        definitions.push(ServeDefinition {
            chart: compiled,
            callbacks,
            ui_sheet,
        });
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("ERROR building Tokio runtime: {err}");
            return ExitCode::from(1);
        }
    };

    let authenticator: Option<std::sync::Arc<dyn starness_runtime::ServeAuthenticator>> =
        auth_token.map(|tok| {
            std::sync::Arc::new(
                starness_runtime::BearerTokenAuthenticator::new(tok).with_env_header(),
            ) as std::sync::Arc<dyn starness_runtime::ServeAuthenticator>
        });
    let options = ServeOptions {
        bind_addr: bind.to_owned(),
        db: db.to_owned(),
        shutdown: None,
        default_budget,
        authenticator,
        allow_unauthenticated_remote: insecure_no_auth,
        cors_allowed_origins,
        allow_purge,
        ..ServeOptions::default()
    };

    if !starness_runtime::is_loopback_bind_addr(&options.bind_addr)
        && options.authenticator.is_none()
        && !options.allow_unauthenticated_remote
    {
        eprintln!(
            "ERROR refusing to bind unauthenticated server to non-loopback address `{}`: set STARNESS_SERVE_TOKEN / --auth-token (or pass --insecure-no-auth behind a trusted proxy/Tailscale)",
            options.bind_addr
        );
        return ExitCode::from(1);
    }

    rt.block_on(async move {
        let (listener, local_addr) = match bind_serve_listener(&options.bind_addr).await {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("ERROR {err:#}");
                return ExitCode::from(1);
            }
        };
        println!(
            "[serve] machines={machine_ids:?} db=`{}` listening on http://{local_addr}",
            options.db
        );
        let _ = std::io::stdout().flush();

        match serve_charts_http(definitions, listener, options).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("ERROR serving statecharts: {err:#}");
                ExitCode::from(1)
            }
        }
    })
}

fn run_acp_server(file: &Path, export: Option<&str>) -> ExitCode {
    let compiled = match compile_starlark_file(file, export) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ERROR {}:\n{err}", file.display());
            return ExitCode::from(1);
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("ERROR building Tokio runtime: {err}");
            return ExitCode::from(1);
        }
    };

    match rt.block_on(serve_chart_as_acp_agent(
        compiled,
        tokio::io::stdin(),
        tokio::io::stdout(),
    )) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ACP server error: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn run_mcp_server(file: &Path, export: Option<&str>, ephemeral: bool) -> ExitCode {
    let compiled = match compile_starlark_file(file, export) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("ERROR {}:\n{err}", file.display());
            return ExitCode::from(1);
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("ERROR building Tokio runtime: {err}");
            return ExitCode::from(1);
        }
    };

    let options = McpServerOptions {
        ephemeral,
        ..McpServerOptions::default()
    };

    match rt.block_on(serve_chart_as_mcp_stdio(
        compiled,
        HostCallbacks::with_builtins(),
        options,
    )) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("MCP server error: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn push_named(actions: &[ActionDef], out: &mut HashSet<String>) {
    for act in actions {
        if let ActionDef::Named(name) = act {
            out.insert(name.clone());
        }
    }
}

fn collect_actions_and_services(
    states: &IndexMap<StateId, StateNodeDef>,
    actions: &mut HashSet<String>,
    services: &mut HashSet<String>,
) {
    for node in states.values() {
        push_named(node.entry(), actions);
        push_named(node.exit(), actions);
        for tr in node.on() {
            push_named(tr.actions(), actions);
        }
        for outcome in node.always().iter().chain(node.on_done().iter()) {
            push_named(&outcome.actions, actions);
        }
        for after_def in node.after() {
            for outcome in &after_def.outcomes {
                push_named(&outcome.actions, actions);
            }
        }
        for inv in node.invoke() {
            services.insert(inv.service_ref().as_service_name().to_owned());
            for outcome in inv.on_done.iter().chain(inv.on_error.iter()) {
                push_named(&outcome.actions, actions);
            }
        }
        if let Some(children) = node.children() {
            collect_actions_and_services(children, actions, services);
        }
    }
}

fn parse_cli_event(raw: &str) -> anyhow::Result<(String, Value)> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        let mut val: Value = serde_json::from_str(trimmed)?;
        let obj = val
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("JSON event must be an object"))?;
        let ty = obj
            .remove("type")
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(|| anyhow::anyhow!("JSON event object must include string field `type`"))?;
        let payload = if obj.is_empty() {
            Value::Null
        } else {
            Value::Object(std::mem::take(obj))
        };
        Ok((ty, payload))
    } else {
        Ok((trimmed.to_owned(), Value::Null))
    }
}

struct StarnessLspContext {
    globals: starlark::environment::Globals,
    doc_module: DocModule,
    builtin_interfaces: HashMap<String, Interface>,
}

impl StarnessLspContext {
    fn new() -> Self {
        let globals = chart_globals();
        let doc_module = globals.documentation();
        let builtin_interfaces = build_builtin_lsp_interfaces();
        Self {
            globals,
            doc_module,
            builtin_interfaces,
        }
    }
}

fn build_builtin_lsp_interfaces() -> HashMap<String, Interface> {
    struct BuiltinModuleLoader<'a> {
        globals: &'a starlark::environment::Globals,
        dialect: &'a starlark::syntax::Dialect,
    }
    impl starlark::eval::FileLoader for BuiltinModuleLoader<'_> {
        fn load(&self, path: &str) -> starlark::Result<starlark::environment::FrozenModule> {
            let (canon_id, src) = resolve_builtin_module(path)
                .ok_or_else(|| anyhow::anyhow!("unknown builtin module `{path}`"))?;
            let ast = AstModule::parse(canon_id, src.to_owned(), self.dialect)
                .map_err(|e| starlark::Error::new_other(anyhow::anyhow!("{e:#}")))?;
            let frozen = Module::with_temp_heap(|m| {
                {
                    let mut eval = Evaluator::new(&m);
                    eval.set_loader(self);
                    eval.eval_module(ast, self.globals)?;
                }
                m.freeze()
                    .map_err(|e| starlark::Error::new_other(anyhow::anyhow!("{e:?}")))
            })?;
            Ok(frozen)
        }
    }

    let builtin_globals = builtin_module_globals();
    let dialect = chart_dialect();
    let loader = BuiltinModuleLoader {
        globals: &builtin_globals,
        dialect: &dialect,
    };
    let mut map = HashMap::new();
    for spec in BUILTIN_MODULES {
        if let Ok(ast) = AstModule::parse(spec.id, spec.source.to_owned(), &dialect)
            && let Ok(frozen) = Module::with_temp_heap(|m| {
                {
                    let mut eval = Evaluator::new(&m);
                    eval.set_loader(&loader);
                    let _ = eval.eval_module(ast, &builtin_globals);
                }
                m.freeze()
            })
        {
            let mut bindings = HashMap::new();
            for name in frozen.names() {
                if let Ok(Some(owned)) = frozen.get_option(name.as_str()) {
                    bindings.insert(name.as_str().to_owned(), Ty::of_value(owned.value()));
                }
            }
            let iface = Interface::new(bindings);
            for alias in spec.aliases {
                map.insert((*alias).to_owned(), iface.clone());
                map.insert(format!("{alias}.star"), iface.clone());
            }
        }
    }
    map
}

impl LspContext for StarnessLspContext {
    fn parse_file_with_contents(&self, uri: &LspUri, content: String) -> LspEvalResult {
        let dialect = chart_dialect();
        let filename = uri.path().to_string_lossy().into_owned();

        match AstModule::parse(&filename, content.clone(), &dialect) {
            Ok(ast) => {
                let mut loads = HashMap::<String, Interface>::new();
                for load in ast.loads() {
                    if let Some(intf) = self.builtin_interfaces.get(load.module_id) {
                        loads.insert(load.module_id.to_owned(), intf.clone());
                    } else if let Some(parent_dir) = uri.path().parent() {
                        let candidate = parent_dir.join(load.module_id);
                        if let Ok(loaded_src) = std::fs::read_to_string(&candidate)
                            && let Ok(loaded_ast) = AstModule::parse(
                                &candidate.to_string_lossy(),
                                loaded_src,
                                &dialect,
                            )
                        {
                            let (_, _, intf, _) =
                                loaded_ast.typecheck(&self.globals, &self.builtin_interfaces);
                            loads.insert(load.module_id.to_owned(), intf);
                        }
                    }
                }
                let (type_errors, _, _, _) = ast.clone().typecheck(&self.globals, &loads);
                let mut diagnostics: Vec<_> = type_errors
                    .into_iter()
                    .map(|err| {
                        eval_message_to_lsp_diagnostic(EvalMessage::from_error(uri.path(), &err))
                    })
                    .collect();

                // When syntax + static types pass, run Starness's semantic/IR/statechart-composition
                // check on local buffers so statechart/secret/cycle/stub errors surface with exact spans in LSP.
                if diagnostics.is_empty()
                    && matches!(uri, LspUri::File(_))
                    && let Err(err) = compile_starlark_artifact_file_with_source(
                        uri.path(),
                        Some(&content),
                        None,
                    )
                {
                    if let Some((ir_diags, _sources)) = err.ir_diagnostics() {
                        for diag in ir_diags {
                            diagnostics.push(eval_message_to_lsp_diagnostic(
                                eval_message_from_ir(diag, uri.path()),
                            ));
                        }
                    } else {
                        let star_err = starlark::Error::new_other(anyhow::anyhow!("{err}"));
                        diagnostics.push(eval_message_to_lsp_diagnostic(EvalMessage::from_error(
                            uri.path(),
                            &star_err,
                        )));
                    }
                }

                LspEvalResult {
                    diagnostics,
                    ast: Some(ast),
                }
            }
            Err(err) => LspEvalResult {
                diagnostics: vec![eval_message_to_lsp_diagnostic(EvalMessage::from_error(
                    uri.path(),
                    &err,
                ))],
                ast: None,
            },
        }
    }

    fn resolve_load(
        &self,
        path: &str,
        current_file: &LspUri,
        workspace_root: Option<&Path>,
    ) -> Result<LspUri, String> {
        if let Some((canon_id, _)) = resolve_builtin_module(path) {
            return Ok(LspUri::Starlark(PathBuf::from(format!("/{canon_id}"))));
        }
        let base = current_file
            .path()
            .parent()
            .or(workspace_root)
            .unwrap_or_else(|| Path::new("."));
        let resolved = std::fs::canonicalize(base.join(path)).unwrap_or_else(|_| base.join(path));
        Ok(LspUri::File(resolved))
    }

    fn render_as_load(
        &self,
        target: &LspUri,
        current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<String, String> {
        if let LspUri::Starlark(p) = target {
            return Ok(p.to_string_lossy().trim_start_matches('/').to_owned());
        }
        if let Some(base) = current_file.path().parent()
            && let Ok(rel) = target.path().strip_prefix(base)
        {
            return Ok(rel.to_string_lossy().into_owned());
        }
        Ok(target.path().to_string_lossy().into_owned())
    }

    fn resolve_string_literal(
        &self,
        _literal: &str,
        _current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<Option<StringLiteralResult>, String> {
        Ok(None)
    }

    fn get_load_contents(&self, uri: &LspUri) -> Result<Option<String>, String> {
        match uri {
            LspUri::Starlark(path) => {
                let key = path.to_string_lossy();
                Ok(resolve_builtin_module(key.as_ref()).map(|(_, src)| src.to_owned()))
            }
            LspUri::File(path) => match std::fs::read_to_string(path) {
                Ok(contents) => Ok(Some(contents)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.to_string()),
            },
            _ => Ok(None),
        }
    }

    fn get_environment(&self, _uri: &LspUri) -> DocModule {
        self.doc_module.clone()
    }

    fn get_uri_for_global_symbol(
        &self,
        _current_file: &LspUri,
        _symbol: &str,
    ) -> Result<Option<LspUri>, String> {
        Ok(None)
    }
}

fn eval_message_from_ir(diag: &IrDiagnostic, current_file: &Path) -> EvalMessage {
    let canonical_cur = std::fs::canonicalize(current_file)
        .unwrap_or_else(|_| current_file.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let raw_cur = current_file.to_string_lossy().into_owned();
    let resolved_span = diag.span.as_ref().and_then(|s| {
        let s_canon = std::fs::canonicalize(&s.file)
            .unwrap_or_else(|_| PathBuf::from(&s.file))
            .to_string_lossy()
            .into_owned();
        if s.file == raw_cur || s.file == canonical_cur || s_canon == canonical_cur {
            Some(ResolvedSpan {
                begin: ResolvedPos {
                    line: s.line.saturating_sub(1) as usize,
                    column: s.col.saturating_sub(1) as usize,
                },
                end: ResolvedPos {
                    line: s.end_line.saturating_sub(1) as usize,
                    column: s.end_col.saturating_sub(1) as usize,
                },
            })
        } else {
            None
        }
    });

    let mut description = diag.error.to_string();
    if resolved_span.is_none()
        && let Some(sp) = &diag.span
    {
        description.push_str(&format!("\nlocation: {sp}"));
    }
    if let Some(help) = &diag.help {
        description.push_str(&format!("\nhelp: {help}"));
    }
    for note in &diag.notes {
        description.push_str(&format!("\nnote: {note}"));
    }

    EvalMessage {
        path: raw_cur,
        span: resolved_span,
        severity: EvalSeverity::Error,
        name: diag.code().to_owned(),
        description,
        full_error_with_span: None,
        original: None,
    }
}

fn run_lsp() -> ExitCode {
    match stdio_server(StarnessLspContext::new()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("LSP server error: {err:#}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod lsp_tests {
    use super::*;
    use starlark_lsp::server::{LspContext, LspUri};

    #[test]
    fn lsp_surfaces_multiple_spanned_ir_diagnostics_for_unsaved_buffer() {
        let ctx = StarnessLspContext::new();
        let path = std::env::temp_dir().join("starness_lsp_unsaved_ir_test.star");
        let uri = LspUri::File(path);
        let content = r#"load("@starness/secrets", "secret")
S = state_space("start", "complete", "compelte", "orphan")

chart = statechart(
    id = "lsp_demo",
    initial = S.start,
    context = {
        "tok": secret("MY_TOKEN"),
    },
    states = {
        S.start: state(
            on = [
                transition(event = "DONE", target = S.compelte),
            ],
        ),
        S.complete: final_state(),
        S.orphan: state(),
    },
)
"#;
        let res = ctx.parse_file_with_contents(&uri, content.to_owned());
        assert!(
            res.diagnostics.len() >= 3,
            "expected multiple spanned diagnostics in LSP, got: {:?}",
            res.diagnostics
        );
        let by_line: Vec<(u32, String, String)> = res
            .diagnostics
            .iter()
            .map(|d| {
                let code = serde_json::to_value(&d.code)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                (d.range.start.line + 1, code, d.message.clone())
            })
            .collect();

        assert!(
            by_line.iter().any(|(l, code, _)| *l == 8 && code == "secret-taint"),
            "expected secret-taint on line 8, got: {by_line:?}"
        );
        assert!(
            by_line.iter().any(|(l, code, msg)| *l == 13
                && code == "unknown-target"
                && msg.contains("did you mean `complete`?")),
            "expected unknown-target on line 13 with fuzzy hint, got: {by_line:?}"
        );
        assert!(
            by_line.iter().any(|(l, code, _)| *l == 17 && code == "unreachable-state"),
            "expected unreachable-state on line 17, got: {by_line:?}"
        );
    }
}
