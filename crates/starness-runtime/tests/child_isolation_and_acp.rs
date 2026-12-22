use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use starness_ir::BillingMode;
use starness_runtime::ExecCtx;
use starness_runtime::builtins::acp::{
    AcpAgentKind, AcpGatewayEnvConfig, build_acp_gateway_injection, detect_acp_agent_kind,
    execute_acp_turn, has_subscription_credentials, should_use_acp_gateway,
};
use starness_runtime::builtins::child_isolation::{
    CHILD_GID_ENV, CHILD_UID_ENV, ChildPrivilegeConfig, DAEMON_ONLY_ENV_VARS, SERVE_TOKEN_ENV,
    register_daemon_token_redactions_from,
};
use starness_runtime::builtins::exec::execute_command;
use starness_runtime::builtins::llm::{AI_GATEWAY_TOKEN_ENV, AI_GATEWAY_URL_ENV};
use starness_runtime::builtins::mcp::{MCP_BRIDGE_TOKEN_ENV, execute_mcp_client_call};
use starness_runtime::builtins::secrets::SecretScrubber;
use starness_runtime::exec_ctx::{InvokeMeta, ToolRuntimeScope};
use starness_runtime::trace::{ProgressKind, TraceEvent, TraceHub};

/// Serializes async tests that mutate process-wide environment variables.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvGuard {
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            saved.push(((*k).to_owned(), std::env::var(k).ok()));
            // SAFETY: callers hold `ENV_LOCK` for the lifetime of `EnvGuard`.
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.iter().rev() {
            // SAFETY: callers hold `ENV_LOCK` for the lifetime of `EnvGuard`.
            unsafe {
                match prev {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

#[test]
fn acp_gateway_builder_claude_codex_gemini_defaults() {
    let gw = AcpGatewayEnvConfig {
        base_url: Some("https://gateway.example.com/".to_owned()),
        token: Some(SecretString::from("gw_test_token_123".to_owned())),
    };
    let empty_env = IndexMap::new();

    let claude = build_acp_gateway_injection(AcpAgentKind::Claude, &gw, &empty_env, &[]);
    let claude_env: HashMap<&str, &str> = claude
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.expose_secret()))
        .collect();
    assert_eq!(
        claude_env.get("ANTHROPIC_BASE_URL").copied(),
        Some("https://gateway.example.com/acp/anthropic")
    );
    assert_eq!(
        claude_env.get("ANTHROPIC_API_KEY").copied(),
        Some("gw_test_token_123")
    );
    assert!(claude.extra_args.is_empty());

    let codex = build_acp_gateway_injection(AcpAgentKind::Codex, &gw, &empty_env, &[]);
    let codex_env: HashMap<&str, &str> = codex
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.expose_secret()))
        .collect();
    assert_eq!(
        codex_env.get("OPENAI_API_KEY").copied(),
        Some("gw_test_token_123")
    );
    assert_eq!(
        codex.extra_args,
        vec![
            "-c",
            r#"model_provider="starness""#,
            "-c",
            r#"model_providers.starness.name="starness""#,
            "-c",
            r#"model_providers.starness.base_url="https://gateway.example.com/acp/openai""#,
            "-c",
            r#"model_providers.starness.env_key="OPENAI_API_KEY""#,
            "-c",
            r#"model_providers.starness.wire_api="responses""#,
        ]
    );

    let gemini = build_acp_gateway_injection(AcpAgentKind::Gemini, &gw, &empty_env, &[]);
    let gemini_env: HashMap<&str, &str> = gemini
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.expose_secret()))
        .collect();
    assert_eq!(
        gemini_env.get("GOOGLE_GEMINI_BASE_URL").copied(),
        Some("https://gateway.example.com/acp/gemini")
    );
    assert_eq!(
        gemini_env.get("GEMINI_API_KEY").copied(),
        Some("gw_test_token_123")
    );
    assert_eq!(
        gemini_env.get("GEMINI_CLI_TRUST_WORKSPACE").copied(),
        Some("true")
    );
    assert!(gemini.extra_args.is_empty());
}

#[test]
fn acp_gateway_builder_respects_explicit_agent_env_overrides() {
    let gw = AcpGatewayEnvConfig {
        base_url: Some("https://gateway.example.com".to_owned()),
        token: Some(SecretString::from("gw_test_token_override".to_owned())),
    };

    // Explicit provider API keys suppress gateway injection entirely.
    let mut claude_byok = IndexMap::new();
    claude_byok.insert(
        "ANTHROPIC_API_KEY".to_owned(),
        SecretString::from("sk-ant-byok".to_owned()),
    );
    let claude_inj = build_acp_gateway_injection(AcpAgentKind::Claude, &gw, &claude_byok, &[]);
    assert!(claude_inj.env.is_empty() && claude_inj.extra_args.is_empty());

    let mut codex_byok = IndexMap::new();
    codex_byok.insert(
        "OPENAI_API_KEY".to_owned(),
        SecretString::from("sk-openai-byok".to_owned()),
    );
    let codex_inj = build_acp_gateway_injection(AcpAgentKind::Codex, &gw, &codex_byok, &[]);
    assert!(codex_inj.env.is_empty() && codex_inj.extra_args.is_empty());

    let mut gemini_byok = IndexMap::new();
    gemini_byok.insert(
        "GOOGLE_API_KEY".to_owned(),
        SecretString::from("AIza-byok".to_owned()),
    );
    let gemini_inj = build_acp_gateway_injection(AcpAgentKind::Gemini, &gw, &gemini_byok, &[]);
    assert!(gemini_inj.env.is_empty() && gemini_inj.extra_args.is_empty());

    // Explicit non-key env vars are preserved and not overwritten.
    let mut custom_base = IndexMap::new();
    custom_base.insert(
        "ANTHROPIC_BASE_URL".to_owned(),
        SecretString::from("https://custom.anthropic.local".to_owned()),
    );
    let partial = build_acp_gateway_injection(AcpAgentKind::Claude, &gw, &custom_base, &[]);
    assert_eq!(partial.env.len(), 1);
    assert_eq!(partial.env[0].0, "ANTHROPIC_API_KEY");

    // Explicit Codex `model_provider` args suppress `-c model_provider="starness"` across
    // separate, fused `-c`, `--config=`, and spaced `=` forms.
    for existing in [
        vec!["-c".to_owned(), r#"model_provider="custom""#.to_owned()],
        vec![r#"-cmodel_provider="custom""#.to_owned()],
        vec![r#"-c=model_provider="custom""#.to_owned()],
        vec![r#"--config=model_provider="custom""#.to_owned()],
        vec!["-c".to_owned(), r#"model_provider = "custom""#.to_owned()],
        vec![r#"--config= model_provider = "custom""#.to_owned()],
    ] {
        let codex_custom_provider =
            build_acp_gateway_injection(AcpAgentKind::Codex, &gw, &IndexMap::new(), &existing);
        assert_eq!(codex_custom_provider.env.len(), 1, "args={existing:?}");
        assert_eq!(codex_custom_provider.env[0].0, "OPENAI_API_KEY");
        assert!(
            codex_custom_provider.extra_args.is_empty(),
            "expected extra_args suppressed for args={existing:?}"
        );
    }

    // Unset gateway URL yields no injection.
    let no_gw = AcpGatewayEnvConfig::default();
    let none_inj = build_acp_gateway_injection(AcpAgentKind::Claude, &no_gw, &IndexMap::new(), &[]);
    assert!(none_inj.env.is_empty() && none_inj.extra_args.is_empty());
}

#[test]
fn detect_acp_agent_kind_covers_cli_and_acp_launchers() {
    assert_eq!(
        detect_acp_agent_kind("CLAUDE_CLI", "/tmp/mock_script.sh", &[]),
        Some(AcpAgentKind::Claude)
    );
    assert_eq!(
        detect_acp_agent_kind("CODEX_CLI", "/tmp/mock_script.sh", &[]),
        Some(AcpAgentKind::Codex)
    );
    assert_eq!(
        detect_acp_agent_kind("AGY_CLI", "agy", &[]),
        None
    );
    assert_eq!(
        detect_acp_agent_kind("ACP", "/usr/local/bin/claude-agent-acp", &[]),
        Some(AcpAgentKind::Claude)
    );
    assert_eq!(
        detect_acp_agent_kind("ACP", "codex-acp", &[]),
        Some(AcpAgentKind::Codex)
    );
    assert_eq!(
        detect_acp_agent_kind("ACP", "/opt/bin/gemini", &["--acp".to_owned()]),
        Some(AcpAgentKind::Gemini)
    );
    assert_eq!(
        detect_acp_agent_kind(
            "ACP",
            "npx",
            &[
                "-y".to_owned(),
                "@google/gemini-cli".to_owned(),
                "--acp".to_owned(),
            ]
        ),
        Some(AcpAgentKind::Gemini)
    );
    assert_eq!(
        detect_acp_agent_kind("ACP", "starness", &["acp".to_owned(), "sub.star".to_owned()]),
        None
    );
}

#[test]
fn child_privilege_config_parsing_valid_partial_and_invalid() {
    let empty = ChildPrivilegeConfig::from_lookup(|_| None).unwrap();
    assert_eq!(empty, ChildPrivilegeConfig { uid: None, gid: None });

    let blank = ChildPrivilegeConfig::from_lookup(|_| Some("   ".to_owned())).unwrap();
    assert_eq!(blank, ChildPrivilegeConfig { uid: None, gid: None });

    let uid_only = ChildPrivilegeConfig::from_lookup(|k| {
        (k == CHILD_UID_ENV).then(|| "1001".to_owned())
    })
    .unwrap();
    assert_eq!(
        uid_only,
        ChildPrivilegeConfig {
            uid: Some(1001),
            gid: None
        }
    );

    let gid_only = ChildPrivilegeConfig::from_lookup(|k| {
        (k == CHILD_GID_ENV).then(|| " 2002 ".to_owned())
    })
    .unwrap();
    assert_eq!(
        gid_only,
        ChildPrivilegeConfig {
            uid: None,
            gid: Some(2002)
        }
    );

    let both = ChildPrivilegeConfig::from_lookup(|k| match k {
        CHILD_UID_ENV => Some("1000".to_owned()),
        CHILD_GID_ENV => Some("1000".to_owned()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        both,
        ChildPrivilegeConfig {
            uid: Some(1000),
            gid: Some(1000)
        }
    );

    let neg = ChildPrivilegeConfig::from_lookup(|k| {
        (k == CHILD_UID_ENV).then(|| "-1".to_owned())
    })
    .expect_err("negative uid must fail");
    assert!(neg.to_string().contains(CHILD_UID_ENV), "err: {neg}");

    let alpha = ChildPrivilegeConfig::from_lookup(|k| {
        (k == CHILD_GID_ENV).then(|| "runner".to_owned())
    })
    .expect_err("non-numeric gid must fail");
    assert!(alpha.to_string().contains(CHILD_GID_ENV), "err: {alpha}");

    let overflow = ChildPrivilegeConfig::from_lookup(|k| {
        (k == CHILD_UID_ENV).then(|| "4294967296".to_owned())
    })
    .expect_err("u32 overflow uid must fail");
    assert!(overflow.to_string().contains(CHILD_UID_ENV), "err: {overflow}");
}

#[test]
fn daemon_token_scrubber_redacts_gateway_and_serve_tokens() {
    let hub = TraceHub::new("scrub_daemon_tokens", HashMap::new());
    let exec = ExecCtx::new(
        Some(Arc::clone(&hub)),
        Some(InvokeMeta {
            invoke_id: "inv_1".to_owned(),
            state: "work".to_owned(),
            src: "@starness/exec".to_owned(),
            ordinal: 0,
            branch_name: None,
        }),
    );
    let mut scrubber = SecretScrubber::with_exec(&exec);
    let gw_tok = "gw_test_token_secret_999888";
    let serve_tok = "serve_secret_bearer_777666";

    register_daemon_token_redactions_from(&mut scrubber, |k| match k {
        AI_GATEWAY_TOKEN_ENV => Some(gw_tok.to_owned()),
        SERVE_TOKEN_ENV => Some(serve_tok.to_owned()),
        _ => None,
    });

    let scrubbed = scrubber.scrub_str(&format!("gw={gw_tok} serve={serve_tok}"));
    assert!(!scrubbed.contains(gw_tok), "gateway token leaked: {scrubbed}");
    assert!(!scrubbed.contains(serve_tok), "serve token leaked: {scrubbed}");
    assert!(scrubbed.contains("<secret:STARNESS_AI_GATEWAY_TOKEN>"));
    assert!(scrubbed.contains("<secret:STARNESS_SERVE_TOKEN>"));

    let ok_out = scrubber
        .scrub_outcome(Ok(json!({ "stdout": format!("leaked {gw_tok} and {serve_tok}") })))
        .unwrap();
    let stdout_str = ok_out["stdout"].as_str().unwrap();
    assert!(!stdout_str.contains(gw_tok));
    assert!(!stdout_str.contains(serve_tok));

    let err_out = scrubber
        .scrub_outcome(Err(anyhow::anyhow!("boom {gw_tok} {serve_tok}")))
        .unwrap_err()
        .to_string();
    assert!(!err_out.contains(gw_tok));
    assert!(!err_out.contains(serve_tok));

    exec.report_progress(ProgressKind::Stdout, format!("trace {gw_tok} {serve_tok}"));
    let events = hub.history();
    let progress_chunk = events
        .iter()
        .find_map(|rec| match &rec.event {
            TraceEvent::ServiceProgress { chunk, .. } => Some(chunk.as_str()),
            _ => None,
        })
        .expect("progress event recorded");
    assert!(!progress_chunk.contains(gw_tok));
    assert!(!progress_chunk.contains(serve_tok));
}

#[cfg(unix)]
#[tokio::test]
async fn exec_strips_all_daemon_env_vars_and_scrubs_output() {
    let _lock = ENV_LOCK.lock().await;
    let gw_tok = "gw_test_token_exec_isolation_4242";
    let serve_tok = "serve_exec_isolation_token_9191";
    let _guard = EnvGuard::set(&[
        (SERVE_TOKEN_ENV, Some(serve_tok)),
        (AI_GATEWAY_TOKEN_ENV, Some(gw_tok)),
        ("STARNESS_TIMER_CALLBACK_URL", Some("https://cp.internal/timers")),
        ("STARNESS_SERVE_AUTH_HEADER", Some("X-Internal-Auth")),
        ("STARNESS_KEEP_AWAKE_CMD", Some("/usr/bin/true")),
        ("STARNESS_KEEP_AWAKE_ACQUIRE_ARGS", Some("--acquire")),
        ("STARNESS_KEEP_AWAKE_RELEASE_ARGS", Some("--release")),
        (CHILD_UID_ENV, None),
        (CHILD_GID_ENV, None),
    ]);

    let hub = TraceHub::new("exec_isolation", HashMap::new());
    let exec = ExecCtx::new(
        Some(Arc::clone(&hub)),
        Some(InvokeMeta {
            invoke_id: "inv_env".to_owned(),
            state: "dump".to_owned(),
            src: "__starness_builtin_exec__".to_owned(),
            ordinal: 0,
            branch_name: None,
        }),
    );

    // 1. End-to-end `@starness/exec` `env` dump proves 0 daemon env vars leak to child.
    let env_out = execute_command(&exec, Value::Null, json!({ "cmd": ["/usr/bin/env"] }))
        .await
        .expect("env command should succeed");
    let dumped = env_out["stdout"].as_str().unwrap_or("");
    for var in DAEMON_ONLY_ENV_VARS {
        let needle = format!("{var}=");
        assert!(
            !dumped.contains(&needle),
            "daemon env var `{var}` leaked into `@starness/exec` child env"
        );
    }
    assert!(!dumped.contains(gw_tok));
    assert!(!dumped.contains(serve_tok));

    // 2. If child prints raw daemon token literals anyway, stdout/stderr/trace are scrubbed.
    let echo_out = execute_command(
        &exec,
        Value::Null,
        json!({
            "cmd": [
                "/bin/sh",
                "-c",
                format!("printf 'out:%s:%s\\n' '{gw_tok}' '{serve_tok}'; printf 'err:%s\\n' '{gw_tok}' >&2")
            ]
        }),
    )
    .await
    .expect("echo command should succeed");
    let stdout = echo_out["stdout"].as_str().unwrap();
    let stderr = echo_out["stderr"].as_str().unwrap();
    assert!(!stdout.contains(gw_tok) && !stdout.contains(serve_tok));
    assert!(!stderr.contains(gw_tok));
    assert!(stdout.contains("<secret:STARNESS_AI_GATEWAY_TOKEN>"));
    assert!(stdout.contains("<secret:STARNESS_SERVE_TOKEN>"));
    for rec in hub.history() {
        if let TraceEvent::ServiceProgress { chunk, .. } = rec.event {
            assert!(!chunk.contains(gw_tok), "gateway token leaked to trace: {chunk}");
            assert!(!chunk.contains(serve_tok), "serve token leaked to trace: {chunk}");
        }
    }

    // 3. Invalid `STARNESS_CHILD_UID` fails cleanly before spawning.
    let _bad_uid = EnvGuard::set(&[(CHILD_UID_ENV, Some("invalid_uid"))]);
    let err = execute_command(&exec, Value::Null, json!({ "cmd": ["/usr/bin/true"] }))
        .await
        .expect_err("invalid STARNESS_CHILD_UID must error");
    assert!(err.to_string().contains(CHILD_UID_ENV), "err: {err}");
}

#[cfg(unix)]
fn write_executable_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write mock script");
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod +x");
    path
}

#[cfg(unix)]
fn compile_artifact_tool_scope() -> (ExecCtx, Value) {
    let star_src = r#"
load("@starness/acp", "artifact_tool", "claude_agent", "invoke_agent")

Report = record(summary = field(str))
submit_report = artifact_tool(name = "submit_report", schema = Report, description = "Submit report", required = False)
agent = claude_agent(id = "rev")

S = state_space("work", "done")
chart = statechart(
    id = "tool_scope_test",
    initial = S.work,
    states = {
        S.work: state(
            invoke = [invoke_agent(agent = agent, prompt = "go", tools = [submit_report], on_done = S.done)],
        ),
        S.done: final_state(),
    },
)
"#;
    let compiled = starness_starlark::compile_starlark_str("tool_scope_test.star", star_src, None)
        .expect("compile chart");
    let tool_idx = compiled
        .tools
        .iter()
        .position(|t| t.name() == "submit_report")
        .expect("submit_report tool");
    let scope = ToolRuntimeScope {
        tools: Arc::new(compiled.tools.clone()),
        type_registry: Arc::new(compiled.type_registry.clone()),
        context_record_type: compiled.context_record_type.clone(),
        ctx_snapshot: json!({}),
    };
    let exec = ExecCtx::empty().with_tools(Some(scope));
    (exec, json!(tool_idx))
}

#[cfg(unix)]
#[tokio::test]
async fn acp_cli_and_acp_turns_strip_daemon_env_inject_gateway_and_preserve_mcp_bridge() {
    let _lock = ENV_LOCK.lock().await;
    let gw_tok = "gw_test_token_acp_turn_555";
    let serve_tok = "serve_acp_turn_secret_888";
    let tmp_dir = std::env::temp_dir().join(format!(
        "starness_acp_isolation_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let empty_home = tmp_dir.join("empty_home");
    std::fs::create_dir_all(&empty_home).unwrap();

    let _guard = EnvGuard::set(&[
        ("HOME", Some(empty_home.to_str().unwrap())),
        ("CLAUDE_CODE_OAUTH_TOKEN", None),
        (AI_GATEWAY_URL_ENV, Some("http://127.0.0.1:19999")),
        (AI_GATEWAY_TOKEN_ENV, Some(gw_tok)),
        (SERVE_TOKEN_ENV, Some(serve_tok)),
        ("STARNESS_TIMER_CALLBACK_URL", Some("https://cp.internal/timers")),
        ("STARNESS_SERVE_AUTH_HEADER", Some("X-Serve-Auth")),
        ("STARNESS_KEEP_AWAKE_CMD", Some("/usr/bin/true")),
        ("STARNESS_KEEP_AWAKE_ACQUIRE_ARGS", Some("--a")),
        ("STARNESS_KEEP_AWAKE_RELEASE_ARGS", Some("--r")),
        (CHILD_UID_ENV, None),
        (CHILD_GID_ENV, None),
    ]);

    // 1. Mock Claude CLI script: dumps env + verifies STARNESS_MCP_BRIDGE_TOKEN + ANTHROPIC_*.
    let claude_dump = tmp_dir.join("claude_env.txt");
    let mock_claude = write_executable_script(
        &tmp_dir,
        "mock_claude.sh",
        &format!(
            "#!/bin/sh\n/usr/bin/env > \"{}\"\nprintf '{{\"result\":\"claude-ok\",\"session_id\":\"s1\",\"is_error\":false}}\\n'\n",
            claude_dump.display()
        ),
    );
    let (exec_with_tools, tool_ref) = compile_artifact_tool_scope();
    let claude_res = execute_acp_turn(
        &exec_with_tools,
        json!({}),
        json!({
            "agent": {
                "id": "claude_gw",
                "protocol": "CLAUDE_CLI",
                "command": mock_claude.to_string_lossy(),
                "args": [],
                "cwd": tmp_dir.to_string_lossy(),
            },
            "prompt": "hello",
            "tools": [tool_ref.clone()],
        }),
    )
    .await
    .expect("mock CLAUDE_CLI turn should succeed");
    assert_eq!(claude_res["text"], "claude-ok");
    let claude_env_txt = std::fs::read_to_string(&claude_dump).unwrap();
    assert!(
        claude_env_txt.contains("ANTHROPIC_BASE_URL=http://127.0.0.1:")
            && claude_env_txt.contains("/acp/anthropic"),
        "CLAUDE_CLI child should point at the per-turn loopback proxy: {claude_env_txt}"
    );
    assert!(
        claude_env_txt.contains("ANTHROPIC_API_KEY=starness_turn_"),
        "CLAUDE_CLI child should receive an ephemeral turn token: {claude_env_txt}"
    );
    assert!(
        !claude_env_txt.contains(gw_tok),
        "real STARNESS_AI_GATEWAY_TOKEN must never enter CLAUDE_CLI child env"
    );
    assert!(
        claude_env_txt.contains(&format!("{MCP_BRIDGE_TOKEN_ENV}=")),
        "STARNESS_MCP_BRIDGE_TOKEN must be preserved on turn MCP bridge children"
    );
    for var in DAEMON_ONLY_ENV_VARS {
        assert!(
            !claude_env_txt.contains(&format!("{var}=")),
            "daemon var `{var}` leaked to CLAUDE_CLI child"
        );
    }

    // 2. Mock Codex CLI script: dumps argv and env, writes `-o` output file.
    let codex_env_dump = tmp_dir.join("codex_env.txt");
    let codex_args_dump = tmp_dir.join("codex_args.txt");
    let mock_codex = write_executable_script(
        &tmp_dir,
        "mock_codex.sh",
        &format!(
            "#!/bin/sh\n/usr/bin/env > \"{}\"\nprintf '%s\\n' \"$@\" > \"{}\"\nOUT=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then shift; OUT=\"$1\"; fi\n  shift\ndone\nif [ -n \"$OUT\" ]; then printf 'codex-ok\\n' > \"$OUT\"; fi\nprintf 'codex-ok\\n'\n",
            codex_env_dump.display(),
            codex_args_dump.display()
        ),
    );
    let codex_res = execute_acp_turn(
        &exec_with_tools,
        json!({}),
        json!({
            "agent": {
                "id": "codex_gw",
                "protocol": "CODEX_CLI",
                "command": mock_codex.to_string_lossy(),
                "args": [],
                "cwd": tmp_dir.to_string_lossy(),
            },
            "prompt": "hello",
            "tools": [tool_ref],
        }),
    )
    .await
    .expect("mock CODEX_CLI turn should succeed");
    assert_eq!(codex_res["text"], "codex-ok");
    let codex_env_txt = std::fs::read_to_string(&codex_env_dump).unwrap();
    let codex_args_txt = std::fs::read_to_string(&codex_args_dump).unwrap();
    assert!(
        codex_env_txt.contains("OPENAI_API_KEY=starness_turn_"),
        "CODEX_CLI child should receive an ephemeral turn token: {codex_env_txt}"
    );
    assert!(
        !codex_env_txt.contains(gw_tok),
        "real STARNESS_AI_GATEWAY_TOKEN must never enter CODEX_CLI child env"
    );
    assert!(codex_env_txt.contains(&format!("{MCP_BRIDGE_TOKEN_ENV}=")));
    assert!(codex_args_txt.contains(r#"model_provider="starness""#));
    assert!(
        codex_args_txt.contains(r#"model_providers.starness.base_url="http://127.0.0.1:"#)
            && codex_args_txt.contains(r#"/acp/openai""#),
        "CODEX_CLI base_url should point at the per-turn loopback proxy: {codex_args_txt}"
    );
    assert!(codex_args_txt.contains(r#"model_providers.starness.wire_api="responses""#));
    for var in DAEMON_ONLY_ENV_VARS {
        assert!(
            !codex_env_txt.contains(&format!("{var}=")),
            "daemon var `{var}` leaked to CODEX_CLI child"
        );
    }

    // 3. Mock Gemini ACP script (pure POSIX /bin/sh JSON-RPC responder).
    let gemini_env_dump = tmp_dir.join("gemini_env.txt");
    let mock_gemini = write_executable_script(
        &tmp_dir,
        "gemini",
        &format!(
            r#"#!/bin/sh
/usr/bin/env > "{}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}\n'
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"gem_s1"}}}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"gem_s1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"gemini-ok"}}}}}}}}\n'
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"stopReason":"end_turn"}}}}\n'
      exit 0
      ;;
  esac
done
"#,
            gemini_env_dump.display()
        ),
    );
    let gemini_res = execute_acp_turn(
        &ExecCtx::empty(),
        json!({}),
        json!({
            "agent": {
                "id": "gemini_gw",
                "protocol": "ACP",
                "command": mock_gemini.to_string_lossy(),
                "args": ["--acp"],
                "cwd": tmp_dir.to_string_lossy(),
            },
            "prompt": "hello",
        }),
    )
    .await
    .expect("mock Gemini ACP turn should succeed");
    assert_eq!(gemini_res["text"], "gemini-ok");
    let gemini_env_txt = std::fs::read_to_string(&gemini_env_dump).unwrap();
    assert!(
        gemini_env_txt.contains("GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:")
            && gemini_env_txt.contains("/acp/gemini"),
        "Gemini ACP child should point at the per-turn loopback proxy: {gemini_env_txt}"
    );
    assert!(
        gemini_env_txt.contains("GEMINI_API_KEY=starness_turn_"),
        "Gemini ACP child should receive an ephemeral turn token: {gemini_env_txt}"
    );
    assert!(
        !gemini_env_txt.contains(gw_tok),
        "real STARNESS_AI_GATEWAY_TOKEN must never enter Gemini ACP child env"
    );
    assert!(gemini_env_txt.contains("GEMINI_CLI_TRUST_WORKSPACE=true"));
    for var in DAEMON_ONLY_ENV_VARS {
        assert!(
            !gemini_env_txt.contains(&format!("{var}=")),
            "daemon var `{var}` leaked to Gemini ACP child"
        );
    }

    // 4. Explicit BYOK key in `agent.env` takes precedence over gateway env.
    let byok_dump = tmp_dir.join("claude_byok_env.txt");
    let mock_claude_byok = write_executable_script(
        &tmp_dir,
        "mock_claude_byok.sh",
        &format!(
            "#!/bin/sh\n/usr/bin/env > \"{}\"\nprintf '{{\"result\":\"byok-ok\",\"session_id\":\"s2\",\"is_error\":false}}\\n'\n",
            byok_dump.display()
        ),
    );
    let _byok_res = execute_acp_turn(
        &ExecCtx::empty(),
        json!({}),
        json!({
            "agent": {
                "id": "claude_byok",
                "protocol": "CLAUDE_CLI",
                "command": mock_claude_byok.to_string_lossy(),
                "args": [],
                "cwd": tmp_dir.to_string_lossy(),
                "env": {
                    "ANTHROPIC_API_KEY": "sk-ant-explicit-byok"
                }
            },
            "prompt": "hello",
        }),
    )
    .await
    .expect("BYOK CLAUDE_CLI turn should succeed");
    let byok_env_txt = std::fs::read_to_string(&byok_dump).unwrap();
    assert!(byok_env_txt.contains("ANTHROPIC_API_KEY=sk-ant-explicit-byok"));
    assert!(!byok_env_txt.contains("ANTHROPIC_BASE_URL=http://127.0.0.1:19999"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[cfg(unix)]
#[tokio::test]
async fn acp_turn_scrubs_gateway_token_from_result_error_and_trace() {
    let _lock = ENV_LOCK.lock().await;
    let gw_tok = "gw_test_token_acp_scrub_777";
    let serve_tok = "serve_acp_scrub_secret_888";
    let _guard = EnvGuard::set(&[
        (AI_GATEWAY_URL_ENV, Some("http://127.0.0.1:19999")),
        (AI_GATEWAY_TOKEN_ENV, Some(gw_tok)),
        (SERVE_TOKEN_ENV, Some(serve_tok)),
        (CHILD_UID_ENV, None),
        (CHILD_GID_ENV, None),
    ]);

    let tmp_dir = std::env::temp_dir().join(format!(
        "starness_acp_scrub_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // 1. Mock agent echoes injected gateway token in stdout/result text.
    let mock_echo = write_executable_script(
        &tmp_dir,
        "mock_claude_echo.sh",
        "#!/bin/sh\nprintf '{\"result\":\"leaked %s\",\"session_id\":\"s1\",\"is_error\":false}\\n' \"$ANTHROPIC_API_KEY\"\n",
    );
    let hub = TraceHub::new("acp_scrub", HashMap::new());
    let exec = ExecCtx::new(
        Some(Arc::clone(&hub)),
        Some(InvokeMeta {
            invoke_id: "inv_acp_scrub".to_owned(),
            state: "work".to_owned(),
            src: "__starness_builtin_acp__".to_owned(),
            ordinal: 0,
            branch_name: None,
        }),
    );
    let res = execute_acp_turn(
        &exec,
        json!({}),
        json!({
            "agent": {
                "id": "claude_echo",
                "protocol": "CLAUDE_CLI",
                "command": mock_echo.to_string_lossy(),
                "args": [],
                "cwd": tmp_dir.to_string_lossy(),
            },
            "prompt": "hello",
        }),
    )
    .await
    .expect("echoing mock CLAUDE_CLI turn should succeed");
    let text = res["text"].as_str().unwrap();
    assert!(!text.contains(gw_tok), "gateway token leaked in result text: {text}");
    assert!(
        !text.contains("starness_turn_"),
        "ephemeral turn token leaked in result text: {text}"
    );
    assert!(
        text.contains("<secret:STARNESS_ACP_TURN_TOKEN>"),
        "expected turn-token redaction placeholder in result text: {text}"
    );
    for rec in hub.history() {
        if let TraceEvent::ServiceProgress { chunk, .. } = rec.event {
            assert!(!chunk.contains(gw_tok), "gateway token leaked in trace: {chunk}");
            assert!(
                !chunk.contains("starness_turn_"),
                "ephemeral turn token leaked in trace: {chunk}"
            );
        }
    }

    // 2. Mock agent echoes injected turn token and a hardcoded real gateway token to stderr and exits non-zero.
    let mock_fail = write_executable_script(
        &tmp_dir,
        "mock_claude_fail.sh",
        &format!(
            "#!/bin/sh\nprintf 'auth failed for %s and {gw_tok}\\n' \"$ANTHROPIC_API_KEY\" >&2\nexit 1\n"
        ),
    );
    let err = execute_acp_turn(
        &exec,
        json!({}),
        json!({
            "agent": {
                "id": "claude_fail",
                "protocol": "CLAUDE_CLI",
                "command": mock_fail.to_string_lossy(),
                "args": [],
                "cwd": tmp_dir.to_string_lossy(),
            },
            "prompt": "hello",
        }),
    )
    .await
    .expect_err("failing mock CLAUDE_CLI turn should return Err");
    let err_msg = err.to_string();
    assert!(!err_msg.contains(gw_tok), "gateway token leaked in error: {err_msg}");
    assert!(
        !err_msg.contains("starness_turn_"),
        "ephemeral turn token leaked in error: {err_msg}"
    );
    assert!(
        err_msg.contains("<secret:STARNESS_ACP_TURN_TOKEN>")
            && err_msg.contains("<secret:STARNESS_AI_GATEWAY_TOKEN>"),
        "expected redaction placeholders in error: {err_msg}"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn acp_loopback_proxy_shields_token_streams_sse_and_attaches_attribution() {
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use secrecy::ExposeSecret;
    use starness_runtime::builtins::gateway_proxy::GatewayCredentialProxyGuard;
    use std::convert::Infallible;
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    struct UpstreamCapture {
        path_and_query: String,
        authorization: Option<String>,
        x_api_key: Option<String>,
        x_goog_api_key: Option<String>,
        x_machine: Option<String>,
        x_run_id: Option<String>,
        x_state: Option<String>,
        body: String,
    }

    let captured = Arc::new(tokio::sync::Mutex::new(Vec::<UpstreamCapture>::new()));
    let captured_srv = Arc::clone(&captured);

    let upstream_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = upstream_listener.accept().await else {
                break;
            };
            let captured_srv = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req: Request<Incoming>| {
                            let captured_srv = Arc::clone(&captured_srv);
                            async move {
                                let path_and_query = req
                                    .uri()
                                    .path_and_query()
                                    .map(|pq| pq.as_str().to_owned())
                                    .unwrap_or_else(|| req.uri().path().to_owned());
                                let hdr = |name: &str| {
                                    req.headers()
                                        .get(name)
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_owned)
                                };
                                let authorization = hdr("authorization");
                                let x_api_key = hdr("x-api-key");
                                let x_goog_api_key = hdr("x-goog-api-key");
                                let x_machine = hdr("x-starness-machine");
                                let x_run_id = hdr("x-starness-run-id");
                                let x_state = hdr("x-starness-state");
                                let body_bytes =
                                    req.into_body().collect().await.unwrap().to_bytes();
                                let body = String::from_utf8_lossy(&body_bytes).into_owned();
                                captured_srv.lock().await.push(UpstreamCapture {
                                    path_and_query,
                                    authorization,
                                    x_api_key,
                                    x_goog_api_key,
                                    x_machine,
                                    x_run_id,
                                    x_state,
                                    body,
                                });
                                let sse = "data: {\"chunk\":1}\n\ndata: {\"chunk\":2}\n\n";
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/event-stream")
                                        .body(Full::new(bytes::Bytes::from_static(sse.as_bytes())))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let hub = TraceHub::with_instance_context(
        "billing_machine",
        Some("run_42".to_owned()),
        0,
        HashMap::new(),
        64,
    );
    let exec = ExecCtx::new(
        Some(Arc::clone(&hub)),
        Some(InvokeMeta {
            invoke_id: "inv_1".to_owned(),
            state: "reviewing".to_owned(),
            src: "__starness_builtin_acp__".to_owned(),
            ordinal: 0,
            branch_name: None,
        }),
    );

    let real_tok = "gw_real_secret_token_999";
    let proxy = GatewayCredentialProxyGuard::spawn(
        &format!("http://127.0.0.1:{}", upstream_addr.port()),
        SecretString::from(real_tok.to_owned()),
        &exec,
    )
    .await
    .expect("spawn loopback proxy");
    let turn_tok = proxy.turn_token().expose_secret().to_owned();
    assert!(turn_tok.starts_with("starness_turn_"));
    assert_ne!(turn_tok, real_tok);

    let client = reqwest::Client::new();

    // 1. Unauthorized call (missing or wrong token) is rejected with 401 and 0 upstream hits.
    let unauth = client
        .post(format!("{}/acp/anthropic/v1/messages", proxy.base_url()))
        .header("x-api-key", "wrong_token")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(captured.lock().await.is_empty());

    // 2. Claude (`x-api-key`) streams SSE, swaps real token, and strips spoofed `x-starness-*`.
    let resp_claude = client
        .post(format!("{}/acp/anthropic/v1/messages", proxy.base_url()))
        .header("x-api-key", &turn_tok)
        .header("x-starness-machine", "spoofed_machine")
        .body(r#"{"model":"claude"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_claude.status(), reqwest::StatusCode::OK);
    let body_claude = resp_claude.text().await.unwrap();
    assert!(body_claude.contains(r#"{"chunk":1}"#) && body_claude.contains(r#"{"chunk":2}"#));

    // 3. Codex (`Authorization: Bearer`) swaps real token.
    let resp_codex = client
        .post(format!("{}/acp/openai/responses", proxy.base_url()))
        .header("authorization", format!("Bearer {turn_tok}"))
        .body(r#"{"model":"codex"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_codex.status(), reqwest::StatusCode::OK);

    // 4. Gemini (`?key=<turn_tok>&alt=sse`) strips `key=` from query and sends `x-goog-api-key`.
    let resp_gemini = client
        .post(format!(
            "{}/acp/gemini/v1beta/models/gemini:streamGenerateContent?key={turn_tok}&alt=sse",
            proxy.base_url()
        ))
        .body(r#"{"contents":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_gemini.status(), reqwest::StatusCode::OK);

    let records = captured.lock().await.clone();
    assert_eq!(records.len(), 3);

    // Verify Claude capture
    assert_eq!(records[0].path_and_query, "/acp/anthropic/v1/messages");
    assert_eq!(records[0].x_api_key.as_deref(), Some(real_tok));
    assert_eq!(records[0].x_machine.as_deref(), Some("billing_machine"));
    assert_eq!(records[0].x_run_id.as_deref(), Some("run_42"));
    assert_eq!(records[0].x_state.as_deref(), Some("reviewing"));
    assert_eq!(records[0].body, r#"{"model":"claude"}"#);

    // Verify Codex capture
    assert_eq!(records[1].path_and_query, "/acp/openai/responses");
    assert_eq!(
        records[1].authorization.as_deref(),
        Some(format!("Bearer {real_tok}").as_str())
    );

    // Verify Gemini capture: query `key=` stripped, `alt=sse` kept, real token in `x-goog-api-key`.
    assert_eq!(
        records[2].path_and_query,
        "/acp/gemini/v1beta/models/gemini:streamGenerateContent?alt=sse"
    );
    assert_eq!(records[2].x_goog_api_key.as_deref(), Some(real_tok));

    // 5. Dropping the proxy closes the loopback listener cleanly.
    let dropped_url = format!("{}/acp/anthropic/v1/messages", proxy.base_url());
    drop(proxy);
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    assert!(
        client.post(&dropped_url).send().await.is_err(),
        "loopback proxy should stop accepting connections after drop"
    );

    upstream_handle.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_stdio_strips_daemon_env_vars() {
    let _lock = ENV_LOCK.lock().await;
    let gw_tok = "gw_test_token_mcp_stdio_333";
    let serve_tok = "serve_mcp_stdio_secret_444";
    let _guard = EnvGuard::set(&[
        (SERVE_TOKEN_ENV, Some(serve_tok)),
        (AI_GATEWAY_TOKEN_ENV, Some(gw_tok)),
        ("STARNESS_TIMER_CALLBACK_URL", Some("https://cp.internal/timers")),
        ("STARNESS_SERVE_AUTH_HEADER", Some("X-Serve-Auth")),
        ("STARNESS_KEEP_AWAKE_CMD", Some("/usr/bin/true")),
        ("STARNESS_KEEP_AWAKE_ACQUIRE_ARGS", Some("--a")),
        ("STARNESS_KEEP_AWAKE_RELEASE_ARGS", Some("--r")),
        (CHILD_UID_ENV, None),
        (CHILD_GID_ENV, None),
    ]);

    let tmp_dir = std::env::temp_dir().join(format!(
        "starness_mcp_isolation_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let env_dump = tmp_dir.join("mcp_env.txt");
    let mock_mcp = write_executable_script(
        &tmp_dir,
        "mock_mcp_server.sh",
        &format!(
            r#"#!/bin/sh
/usr/bin/env > "{}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"mock","version":"1.0"}}}}}}\n' "${{id:-0}}"
      ;;
    *'"method":"tools/call"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"ok"}}],"isError":false}}}}\n' "${{id:-1}}"
      ;;
  esac
done
"#,
            env_dump.display()
        ),
    );

    let out = execute_mcp_client_call(
        &ExecCtx::empty(),
        Value::Null,
        json!({
            "server": {
                "id": "mock_stdio",
                "transport": "STDIO",
                "command": mock_mcp.to_string_lossy(),
                "args": [],
                "env": {
                    "CUSTOM_MCP_VAR": "present_ok"
                }
            },
            "tool": "ping",
            "arguments": {}
        }),
    )
    .await
    .expect("stdio MCP call should succeed");
    assert_eq!(out["text"], "ok");

    let dumped = std::fs::read_to_string(&env_dump).unwrap();
    assert!(dumped.contains("CUSTOM_MCP_VAR=present_ok"));
    for var in DAEMON_ONLY_ENV_VARS {
        assert!(
            !dumped.contains(&format!("{var}=")),
            "daemon var `{var}` leaked into stdio `@starness/mcp` child"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

/// Live local verification invoking the real `claude`, `codex`, and `gemini` CLI binaries against
/// an in-process HTTP mock gateway to confirm each CLI honors the injected gateway base URL,
/// auth token, and Codex HTTP Responses provider flags.
///
/// Run with: `cargo test -p starness-runtime --test child_isolation_and_acp live_local_clis -- --ignored --nocapture`
#[cfg(unix)]
#[ignore]
#[tokio::test]
async fn live_local_clis_hit_mock_http_gateway() {
    use http_body_util::Full;
    use hyper::body::{Bytes, Incoming};
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let _lock = ENV_LOCK.lock().await;
    let gw_tok = "gw_test_token_live_mock_2026";
    let serve_tok = "serve_live_mock_secret_2026";

    type CapturedRequests = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let captured_paths: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();

    let paths_for_srv = Arc::clone(&captured_paths);
    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let paths = Arc::clone(&paths_for_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let paths = Arc::clone(&paths);
                    async move {
                        let path = req.uri().path().to_owned();
                        let auth = req
                            .headers()
                            .get("authorization")
                            .or_else(|| req.headers().get("x-api-key"))
                            .or_else(|| req.headers().get("x-goog-api-key"))
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        paths.lock().unwrap().push((path.clone(), auth));

                        let (ct, body) = if path.starts_with("/acp/anthropic/") {
                            (
                                "text/event-stream",
                                concat!(
                                    "event: message_start\n",
                                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
                                    "event: content_block_start\n",
                                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                    "event: content_block_delta\n",
                                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"pong\"}}\n\n",
                                    "event: content_block_stop\n",
                                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                    "event: message_delta\n",
                                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}\n\n",
                                    "event: message_stop\n",
                                    "data: {\"type\":\"message_stop\"}\n\n"
                                )
                                .to_owned(),
                            )
                        } else if path.starts_with("/acp/openai/") {
                            (
                                "text/event-stream",
                                concat!(
                                    "event: response.created\n",
                                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
                                    "event: response.output_item.added\n",
                                    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                                    "event: response.output_text.delta\n",
                                    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"pong\"}\n\n",
                                    "event: response.output_item.done\n",
                                    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"pong\"}]}}\n\n",
                                    "event: response.completed\n",
                                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"pong\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
                                )
                                .to_owned(),
                            )
                        } else {
                            (
                                "text/event-stream",
                                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"pong\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                                    .to_owned(),
                            )
                        };

                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", ct)
                                .body(Full::new(Bytes::from(body)))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let _guard = EnvGuard::set(&[
        (AI_GATEWAY_URL_ENV, Some(&format!("http://{gw_addr}"))),
        (AI_GATEWAY_TOKEN_ENV, Some(gw_tok)),
        (SERVE_TOKEN_ENV, Some(serve_tok)),
        (CHILD_UID_ENV, None),
        (CHILD_GID_ENV, None),
    ]);

    let tmp_dir = std::env::temp_dir().join(format!("starness_live_cli_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // 1. Live `claude` CLI
    let claude_res = execute_acp_turn(
        &ExecCtx::empty(),
        json!({}),
        json!({
            "agent": {
                "id": "live_claude",
                "protocol": "CLAUDE_CLI",
                "command": "claude",
                "args": [],
                "cwd": tmp_dir.to_string_lossy(),
                "timeout_ms": 20_000,
            },
            "prompt": "Reply with pong only.",
        }),
    )
    .await;
    eprintln!("live claude result: {claude_res:?}");

    // 2. Live `codex` CLI
    let codex_res = execute_acp_turn(
        &ExecCtx::empty(),
        json!({}),
        json!({
            "agent": {
                "id": "live_codex",
                "protocol": "CODEX_CLI",
                "command": "codex",
                "args": ["--skip-git-repo-check"],
                "cwd": tmp_dir.to_string_lossy(),
                "timeout_ms": 20_000,
            },
            "prompt": "Reply with pong only.",
        }),
    )
    .await;
    eprintln!("live codex result: {codex_res:?}");

    // 3. Live `gemini` ACP
    let gemini_res = execute_acp_turn(
        &ExecCtx::empty(),
        json!({}),
        json!({
            "agent": {
                "id": "live_gemini",
                "protocol": "ACP",
                "command": "gemini",
                "args": ["--acp"],
                "cwd": tmp_dir.to_string_lossy(),
                "timeout_ms": 25_000,
            },
            "prompt": "Reply with pong only.",
        }),
    )
    .await;
    eprintln!("live gemini result: {gemini_res:?}");

    let seen = captured_paths.lock().unwrap().clone();
    eprintln!("captured gateway requests: {seen:?}");

    for (label, prefix) in [
        ("claude", "/acp/anthropic/"),
        ("codex", "/acp/openai/"),
        ("gemini", "/acp/gemini/"),
    ] {
        assert!(
            seen.iter().any(|(p, auth)| {
                p.starts_with(prefix) && auth.as_deref().is_some_and(|h| h.contains(gw_tok))
            }),
            "expected {label} to hit {prefix}* with gateway token in auth header, got {seen:?}"
        );
    }

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn acp_gateway_builder_opencode_and_override_precedence() {
    assert_eq!(
        detect_acp_agent_kind("ACP", "/usr/local/bin/opencode", &["acp".to_owned()]),
        Some(AcpAgentKind::OpenCode)
    );
    assert_eq!(
        detect_acp_agent_kind(
            "ACP",
            "npx",
            &["-y".to_owned(), "opencode-ai".to_owned(), "acp".to_owned()]
        ),
        Some(AcpAgentKind::OpenCode)
    );

    let gw = AcpGatewayEnvConfig {
        base_url: Some("https://gateway.example.com/".to_owned()),
        token: Some(SecretString::from("gw_test_token_opencode".to_owned())),
    };
    let empty_env = IndexMap::new();
    let inj = build_acp_gateway_injection(AcpAgentKind::OpenCode, &gw, &empty_env, &[]);
    assert!(inj.extra_args.is_empty());
    let cfg_str = inj
        .env
        .iter()
        .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
        .map(|(_, v)| v.expose_secret())
        .expect("OPENCODE_CONFIG_CONTENT injected");
    let cfg: Value = serde_json::from_str(cfg_str).expect("valid OpenCode JSON config");
    assert_eq!(
        cfg["provider"]["anthropic"]["options"]["baseURL"],
        "https://gateway.example.com/acp/anthropic/v1"
    );
    assert_eq!(
        cfg["provider"]["anthropic"]["options"]["apiKey"],
        "gw_test_token_opencode"
    );
    assert_eq!(
        cfg["provider"]["openai"]["options"]["baseURL"],
        "https://gateway.example.com/acp/openai/v1"
    );
    assert_eq!(
        cfg["provider"]["google"]["options"]["baseURL"],
        "https://gateway.example.com/acp/gemini/v1beta"
    );
    assert_eq!(
        cfg["provider"]["mistral"]["options"]["baseURL"],
        "https://gateway.example.com/llm/mistral/v1"
    );
    assert_eq!(
        cfg["provider"]["fireworks-ai"]["options"]["baseURL"],
        "https://gateway.example.com/llm/fireworks-ai/v1"
    );

    // Explicit OPENCODE_CONFIG_CONTENT or provider BYOK key skips gateway injection.
    for override_key in ["OPENCODE_CONFIG_CONTENT", "ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
        let mut byok = IndexMap::new();
        byok.insert(override_key.to_owned(), SecretString::from("user_val".to_owned()));
        let skipped = build_acp_gateway_injection(AcpAgentKind::OpenCode, &gw, &byok, &[]);
        assert!(
            skipped.env.is_empty(),
            "expected {override_key} to disable OpenCode gateway injection"
        );
    }
}

#[test]
fn acp_billing_mode_and_subscription_credential_detection() {
    // Pure policy matrix.
    assert!(!should_use_acp_gateway(BillingMode::Subscription, false, false, true));
    assert!(!should_use_acp_gateway(BillingMode::Local, false, false, true));
    assert!(should_use_acp_gateway(BillingMode::Api, false, true, true));
    assert!(!should_use_acp_gateway(BillingMode::Api, true, false, true));
    assert!(should_use_acp_gateway(BillingMode::Auto, false, false, true));
    assert!(!should_use_acp_gateway(BillingMode::Auto, false, true, true));
    assert!(!should_use_acp_gateway(BillingMode::Auto, true, false, true));
    assert!(!should_use_acp_gateway(BillingMode::Auto, false, false, false));

    let tmp_home = std::env::temp_dir().join(format!(
        "starness_sub_detect_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&tmp_home).unwrap();
    let empty_env = IndexMap::new();

    // Empty home dir has no subscription credentials for any agent.
    for kind in [
        AcpAgentKind::Claude,
        AcpAgentKind::Codex,
        AcpAgentKind::Gemini,
        AcpAgentKind::OpenCode,
    ] {
        assert!(
            !has_subscription_credentials(kind, Some(&tmp_home), &empty_env),
            "expected no subscription credentials in empty home for {kind:?}"
        );
    }

    // Claude OAuth via env or ~/.claude/.credentials.json.
    let mut claude_oauth_env = IndexMap::new();
    claude_oauth_env.insert(
        "CLAUDE_CODE_OAUTH_TOKEN".to_owned(),
        SecretString::from("oauth_tok_123".to_owned()),
    );
    assert!(has_subscription_credentials(
        AcpAgentKind::Claude,
        Some(&tmp_home),
        &claude_oauth_env
    ));
    std::fs::create_dir_all(tmp_home.join(".claude")).unwrap();
    std::fs::write(
        tmp_home.join(".claude").join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"tok_abc"}}"#,
    )
    .unwrap();
    assert!(has_subscription_credentials(
        AcpAgentKind::Claude,
        Some(&tmp_home),
        &empty_env
    ));

    // Codex API-key-only auth.json must NOT count as subscription; OAuth tokens MUST count.
    std::fs::create_dir_all(tmp_home.join(".codex")).unwrap();
    std::fs::write(
        tmp_home.join(".codex").join("auth.json"),
        r#"{"OPENAI_API_KEY":"sk-test"}"#,
    )
    .unwrap();
    assert!(!has_subscription_credentials(
        AcpAgentKind::Codex,
        Some(&tmp_home),
        &empty_env
    ));
    std::fs::write(
        tmp_home.join(".codex").join("auth.json"),
        r#"{"tokens":{"access_token":"chatgpt_oauth_tok"}}"#,
    )
    .unwrap();
    assert!(has_subscription_credentials(
        AcpAgentKind::Codex,
        Some(&tmp_home),
        &empty_env
    ));

    // Gemini ~/.gemini/oauth_creds.json.
    std::fs::create_dir_all(tmp_home.join(".gemini")).unwrap();
    std::fs::write(
        tmp_home.join(".gemini").join("oauth_creds.json"),
        r#"{"refresh_token":"gem_refresh_tok"}"#,
    )
    .unwrap();
    assert!(has_subscription_credentials(
        AcpAgentKind::Gemini,
        Some(&tmp_home),
        &empty_env
    ));

    // OpenCode ~/.local/share/opencode/auth.json.
    std::fs::create_dir_all(tmp_home.join(".local/share/opencode")).unwrap();
    std::fs::write(
        tmp_home.join(".local/share/opencode/auth.json"),
        r#"{"anthropic":{"type":"oauth","access":"oc_oauth_tok"}}"#,
    )
    .unwrap();
    assert!(has_subscription_credentials(
        AcpAgentKind::OpenCode,
        Some(&tmp_home),
        &empty_env
    ));

    let _ = std::fs::remove_dir_all(&tmp_home);
}

#[cfg(unix)]
#[tokio::test]
async fn acp_execute_turn_respects_billing_subscription_and_auto_fallback_with_opencode() {
    use std::os::unix::fs::PermissionsExt;

    let _lock = ENV_LOCK.lock().await;
    let tmp_dir = std::env::temp_dir().join(format!(
        "starness_acp_billing_test_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let empty_home = tmp_dir.join("empty_home");
    std::fs::create_dir_all(&empty_home).unwrap();

    let gw_tok = "gw_test_token_billing_secret";
    let _guard = EnvGuard::set(&[
        ("HOME", Some(empty_home.to_str().unwrap())),
        ("CLAUDE_CODE_OAUTH_TOKEN", None),
        (AI_GATEWAY_URL_ENV, Some("https://gateway.example.com")),
        (AI_GATEWAY_TOKEN_ENV, Some(gw_tok)),
        (SERVE_TOKEN_ENV, Some("serve_test_token_billing")),
        (CHILD_UID_ENV, None),
        (CHILD_GID_ENV, None),
    ]);

    // Mock OpenCode ACP server script that dumps its env to a file and completes one ACP turn.
    let opencode_env_file = tmp_dir.join("opencode.env");
    let opencode_script = tmp_dir.join("opencode");
    std::fs::write(
        &opencode_script,
        format!(
            r#"#!/bin/sh
env > "{env_file}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"sess-oc"}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn","usage":{{"inputTokens":10,"outputTokens":5}}}}}}\n' "$id"
      exit 0
      ;;
  esac
done
"#,
            env_file = opencode_env_file.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&opencode_script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&opencode_script, perms).unwrap();

    // 1. `billing = "subscription"` must NEVER inject OPENCODE_CONFIG_CONTENT even with empty HOME.
    let sub_out = execute_acp_turn(
        &ExecCtx::empty(),
        json!({}),
        json!({
            "agent": {
                "id": "oc_sub",
                "protocol": "ACP",
                "command": opencode_script.to_string_lossy(),
                "args": ["acp"],
                "cwd": tmp_dir.to_string_lossy(),
                "billing": "subscription",
                "timeout_ms": 10_000,
            },
            "prompt": "hello",
        }),
    )
    .await
    .expect("opencode subscription turn succeeds");
    assert_eq!(sub_out["usage"]["billing"], "subscription");
    let env_sub = std::fs::read_to_string(&opencode_env_file).unwrap();
    assert!(!env_sub.contains("OPENCODE_CONFIG_CONTENT="));
    assert!(!env_sub.contains(gw_tok));

    // 2. `billing = "auto"` with empty HOME falls back to gateway via loopback proxy and logs it.
    let trace_hub = TraceHub::new("opencode_billing", HashMap::new());
    let exec_with_trace = ExecCtx::new(
        Some(Arc::clone(&trace_hub)),
        Some(InvokeMeta {
            invoke_id: "inv_oc_auto".to_owned(),
            state: "work".to_owned(),
            src: "__starness_builtin_acp__".to_owned(),
            ordinal: 0,
            branch_name: None,
        }),
    );
    let auto_out = execute_acp_turn(
        &exec_with_trace,
        json!({}),
        json!({
            "agent": {
                "id": "oc_auto",
                "protocol": "ACP",
                "command": opencode_script.to_string_lossy(),
                "args": ["acp"],
                "cwd": tmp_dir.to_string_lossy(),
                "billing": "auto",
                "timeout_ms": 10_000,
            },
            "prompt": "hello",
        }),
    )
    .await
    .expect("opencode auto fallback turn succeeds");
    assert_eq!(auto_out["usage"]["billing"], "api");
    let env_auto = std::fs::read_to_string(&opencode_env_file).unwrap();
    assert!(env_auto.contains("OPENCODE_CONFIG_CONTENT="));
    assert!(env_auto.contains("http://127.0.0.1:"));
    assert!(env_auto.contains("starness_turn_"));
    assert!(!env_auto.contains(gw_tok));

    let saw_fallback_log = trace_hub.history().iter().any(|rec| {
        matches!(
            &rec.event,
            TraceEvent::ServiceProgress { chunk, .. }
                if chunk.contains("routing")
                    && chunk.contains("via AI gateway")
                    && chunk.contains(r#"billing="subscription""#)
        )
    });
    assert!(
        saw_fallback_log,
        "expected progress log explaining AI gateway fallback in auto mode"
    );

    // 3. `billing = "auto"` with ~/.local/share/opencode/auth.json present skips gateway injection.
    std::fs::create_dir_all(empty_home.join(".local/share/opencode")).unwrap();
    std::fs::write(
        empty_home.join(".local/share/opencode/auth.json"),
        r#"{"anthropic":{"type":"oauth","access":"oc_sub_tok"}}"#,
    )
    .unwrap();
    let sub_auto_out = execute_acp_turn(
        &ExecCtx::empty(),
        json!({}),
        json!({
            "agent": {
                "id": "oc_auto_sub",
                "protocol": "ACP",
                "command": opencode_script.to_string_lossy(),
                "args": ["acp"],
                "cwd": tmp_dir.to_string_lossy(),
                "billing": "auto",
                "timeout_ms": 10_000,
            },
            "prompt": "hello",
        }),
    )
    .await
    .expect("opencode auto with subscription auth succeeds");
    assert_eq!(sub_auto_out["usage"]["billing"], "subscription");
    let env_auto_sub = std::fs::read_to_string(&opencode_env_file).unwrap();
    assert!(!env_auto_sub.contains("OPENCODE_CONFIG_CONTENT="));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
