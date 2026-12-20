//! MCP OAuth 2.1 browser login (`starness auth login`) and OS Keychain-backed
//! [`rmcp::transport::auth::CredentialStore`].
//!
//! Credentials are stored under Keychain service `starness.mcp.oauth` with account:
//! - `<machine_id>/<normalized_url>` when scoped to a specific machine (`--machine <id>`), or
//! - `<normalized_url>` for the global default.
//!
//! At runtime, `@starness/mcp` resolves machine-scoped credentials first and falls back to the
//! global entry for that server URL.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationRequest, CredentialStore, OAuthState,
    StoredCredentials,
};
use secrecy::{ExposeSecret, SecretString};
use starness_ir::CredentialScope;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use crate::builtins::secrets::{
    MCP_OAUTH_KEYCHAIN_SERVICE, keychain_delete, keychain_get_optional,
    keychain_get_scoped_with_scope, keychain_set, scoped_keychain_account,
};
use crate::exec_ctx::ExecCtx;
use crate::trace::ProgressKind;

/// Normalizes an MCP server URL for consistent Keychain account lookups.
pub fn normalize_mcp_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_owned()
}

fn register_oauth_tokens_from_json(exec: Option<&ExecCtx>, raw_json: &str) {
    let Some(exec) = exec else {
        return;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return;
    };
    let Some(token_resp) = val.get("token_response").and_then(serde_json::Value::as_object) else {
        return;
    };
    if let Some(access) = token_resp
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        exec.register_secret_redaction(
            SecretString::from(access.to_owned()),
            "<secret:MCP_OAUTH_TOKEN>",
        );
    }
    if let Some(refresh) = token_resp
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        exec.register_secret_redaction(
            SecretString::from(refresh.to_owned()),
            "<secret:MCP_OAUTH_REFRESH_TOKEN>",
        );
    }
}

/// OS Keychain-backed [`CredentialStore`] for `rmcp`'s OAuth 2.1 [`AuthorizationManager`].
///
/// Honors `STARNESS_KEYCHAIN_MOCK_FILE` for headless CI / integration tests.
#[derive(Clone)]
pub struct KeychainCredentialStore {
    url: String,
    read_scope: CredentialScope,
    write_scope: CredentialScope,
    preloaded: Arc<Mutex<Option<Option<SecretString>>>>,
    exec: Option<ExecCtx>,
}

impl std::fmt::Debug for KeychainCredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeychainCredentialStore")
            .field("url", &self.url)
            .field("read_scope", &self.read_scope)
            .field("write_scope", &self.write_scope)
            .field("has_exec", &self.exec.is_some())
            .finish_non_exhaustive()
    }
}

impl KeychainCredentialStore {
    /// Creates a store pinned to a scope already resolved by a single Keychain probe,
    /// avoiding repeated probes and TOCTOU scope drift on token refresh writes.
    pub fn for_resolved_scope(
        url: &str,
        scope: CredentialScope,
        preloaded: Option<SecretString>,
        exec: Option<ExecCtx>,
    ) -> Self {
        Self {
            url: normalize_mcp_url(url),
            read_scope: scope.clone(),
            write_scope: scope,
            preloaded: Arc::new(Mutex::new(Some(preloaded))),
            exec,
        }
    }

    /// Creates a store for runtime reads (checking `machine_id` first, then global fallback)
    /// and token-refresh writes (writing back to whichever scope held the credentials).
    pub fn for_runtime(url: &str, machine_id: Option<&str>, exec: Option<ExecCtx>) -> anyhow::Result<Self> {
        let norm_url = normalize_mcp_url(url);
        let read_scope = CredentialScope::from_machine_id(machine_id);
        let found = keychain_get_scoped_with_scope(MCP_OAUTH_KEYCHAIN_SERVICE, &norm_url, machine_id)?;
        let (write_scope, preloaded) = match found {
            Some((scope, raw)) => (scope, Some(raw)),
            None => (CredentialScope::Global, None),
        };
        Ok(Self {
            url: norm_url,
            read_scope,
            write_scope,
            preloaded: Arc::new(Mutex::new(Some(preloaded))),
            exec,
        })
    }

    /// Creates a store targeting an explicit scope (either global or `--machine <id>`) for login/logout.
    pub fn for_explicit_scope(url: &str, machine_id: Option<&str>) -> Self {
        let norm_url = normalize_mcp_url(url);
        let scope = CredentialScope::from_machine_id(machine_id);
        Self {
            url: norm_url,
            read_scope: scope.clone(),
            write_scope: scope,
            preloaded: Arc::new(Mutex::new(None)),
            exec: None,
        }
    }

    pub fn write_scope(&self) -> &CredentialScope {
        &self.write_scope
    }

    pub fn write_account(&self) -> String {
        self.write_scope.keychain_account(&self.url)
    }
}

#[async_trait]
impl CredentialStore for KeychainCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let preloaded = self
            .preloaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let raw_opt = match preloaded {
            Some(cached) => cached,
            None => {
                let machine_id = match &self.read_scope {
                    CredentialScope::Machine(m) => Some(m.as_str()),
                    CredentialScope::Global | CredentialScope::Channel(_) => None,
                };
                keychain_get_scoped_with_scope(MCP_OAUTH_KEYCHAIN_SERVICE, &self.url, machine_id)
                    .map_err(|e| AuthError::CredentialStoreError(format!("{e:#}")))?
                    .map(|(_, raw)| raw)
            }
        };

        let Some(raw) = raw_opt else {
            return Ok(None);
        };
        register_oauth_tokens_from_json(self.exec.as_ref(), raw.expose_secret());
        let creds: StoredCredentials = serde_json::from_str(raw.expose_secret()).map_err(|e| {
            AuthError::CredentialStoreError(format!("corrupt MCP OAuth credentials JSON: {e}"))
        })?;
        Ok(Some(creds))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let encoded = serde_json::to_string(&credentials).map_err(|e| {
            AuthError::CredentialStoreError(format!("failed serializing OAuth credentials: {e}"))
        })?;
        register_oauth_tokens_from_json(self.exec.as_ref(), &encoded);
        let account = self.write_account();
        keychain_set(
            MCP_OAUTH_KEYCHAIN_SERVICE,
            &account,
            &SecretString::from(encoded),
        )
        .map_err(|e| AuthError::CredentialStoreError(format!("{e:#}")))
    }

    async fn clear(&self) -> Result<(), AuthError> {
        let account = self.write_account();
        let _ = keychain_delete(MCP_OAUTH_KEYCHAIN_SERVICE, &account)
            .map_err(|e| AuthError::CredentialStoreError(format!("{e:#}")))?;
        Ok(())
    }
}

/// Result summary returned after a successful interactive `starness auth login`.
#[derive(Debug, Clone)]
pub struct McpOAuthLoginSummary {
    pub url: String,
    pub service: String,
    pub account: String,
}

/// Runs an interactive OAuth 2.1 PKCE browser login flow for a remote MCP server and persists
/// the resulting credentials in the OS Keychain (`starness.mcp.oauth`).
pub async fn mcp_oauth_login(
    url: &str,
    machine_id: Option<&str>,
    scopes: &[String],
    no_open: bool,
) -> anyhow::Result<McpOAuthLoginSummary> {
    let norm_url = normalize_mcp_url(url);
    if norm_url.is_empty() {
        bail!("MCP server URL must not be empty");
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("failed binding local OAuth callback listener on 127.0.0.1")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let store = KeychainCredentialStore::for_explicit_scope(&norm_url, machine_id);
    let account = store.write_account();

    let mut manager = AuthorizationManager::new(&norm_url)
        .await
        .with_context(|| format!("failed creating OAuth manager for `{norm_url}`"))?;
    manager.set_credential_store(store);

    let mut oauth = OAuthState::Unauthorized(manager);
    let mut auth_req = AuthorizationRequest::new(&redirect_uri)
        .with_client_name("starness")
        .with_initial_scope_selection();
    if !scopes.is_empty() {
        auth_req = auth_req.with_scopes(scopes.to_vec());
    }

    oauth
        .start_authorization(auth_req)
        .await
        .with_context(|| format!("OAuth discovery/registration failed for `{norm_url}`"))?;

    let auth_url = oauth
        .get_authorization_url()
        .await
        .context("failed generating OAuth authorization URL")?;

    eprintln!("Authorize Starness with `{norm_url}` in your browser:");
    eprintln!("  {auth_url}");
    if !no_open {
        open_browser(&auth_url);
    }
    eprintln!("Waiting for OAuth callback on {redirect_uri} (timeout: 5 minutes)...");

    let callback = tokio::time::timeout(
        Duration::from_secs(300),
        await_oauth_callback(&listener),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for OAuth browser callback"))??;

    if let Some(err) = callback.error {
        let desc = callback.error_description.unwrap_or_default();
        bail!("OAuth authorization denied: {err} {desc}");
    }

    let code = callback
        .code
        .ok_or_else(|| anyhow::anyhow!("OAuth callback missing `code` parameter"))?;
    let state = callback
        .state
        .ok_or_else(|| anyhow::anyhow!("OAuth callback missing `state` parameter"))?;

    oauth
        .handle_callback_with_issuer(&code, &state, callback.iss.as_deref())
        .await
        .context("failed exchanging OAuth authorization code for token")?;

    Ok(McpOAuthLoginSummary {
        url: norm_url,
        service: MCP_OAUTH_KEYCHAIN_SERVICE.to_owned(),
        account,
    })
}

/// Deletes stored MCP OAuth credentials for `(url, machine_id)` from the OS Keychain.
pub fn mcp_oauth_logout(url: &str, machine_id: Option<&str>) -> anyhow::Result<bool> {
    let norm_url = normalize_mcp_url(url);
    let account = scoped_keychain_account(machine_id, &norm_url);
    keychain_delete(MCP_OAUTH_KEYCHAIN_SERVICE, &account)
}

/// Checks whether stored MCP OAuth credentials exist for `(url, machine_id)` (exact scope or fallback).
pub fn mcp_oauth_status(url: &str, machine_id: Option<&str>) -> anyhow::Result<Option<String>> {
    let norm_url = normalize_mcp_url(url);
    if let Some(m) = machine_id.map(str::trim).filter(|m| !m.is_empty()) {
        let scoped = scoped_keychain_account(Some(m), &norm_url);
        if keychain_get_optional(MCP_OAUTH_KEYCHAIN_SERVICE, &scoped)?.is_some() {
            return Ok(Some(scoped));
        }
    }
    if keychain_get_optional(MCP_OAUTH_KEYCHAIN_SERVICE, &norm_url)?.is_some() {
        return Ok(Some(norm_url));
    }
    Ok(None)
}

/// Loads stored OAuth 2.1 credentials (machine-scoped first, then global fallback) in a single
/// OS Keychain probe and prepares an [`AuthorizationManager`] ready to wrap a `reqwest::Client`.
///
/// Registers both `access_token` and `refresh_token` with `exec` on load and on every subsequent
/// token-refresh `save` performed by `rmcp`.
pub async fn maybe_build_oauth_manager(
    url: &str,
    exec: &ExecCtx,
) -> anyhow::Result<Option<AuthorizationManager>> {
    let norm_url = normalize_mcp_url(url);
    let (resolved_scope, raw_creds) =
        match keychain_get_scoped_with_scope(MCP_OAUTH_KEYCHAIN_SERVICE, &norm_url, exec.machine_id()) {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(None),
            Err(err) => {
                exec.report_progress(
                    ProgressKind::Log,
                    format!("OS keychain unavailable for MCP OAuth `{norm_url}`: {err:#}"),
                );
                return Ok(None);
            }
        };

    register_oauth_tokens_from_json(Some(exec), raw_creds.expose_secret());
    let store = KeychainCredentialStore::for_resolved_scope(
        &norm_url,
        resolved_scope,
        Some(raw_creds),
        Some(exec.clone()),
    );
    let mut manager = AuthorizationManager::new(&norm_url)
        .await
        .with_context(|| format!("failed creating OAuth manager for `{norm_url}`"))?;
    manager.set_credential_store(store);

    let loaded = manager
        .initialize_from_store()
        .await
        .with_context(|| format!("failed loading stored OAuth credentials for `{norm_url}`"))?;
    if !loaded {
        return Ok(None);
    }

    if let Ok(access_token) = manager.get_access_token().await
        && !access_token.is_empty()
    {
        exec.register_secret_redaction(
            SecretString::from(access_token),
            "<secret:MCP_OAUTH_TOKEN>",
        );
    }
    Ok(Some(manager))
}

struct OAuthCallbackParams {
    code: Option<String>,
    state: Option<String>,
    iss: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn await_oauth_callback(listener: &TcpListener) -> anyhow::Result<OAuthCallbackParams> {
    loop {
        let (stream, _) = listener.accept().await?;
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).await? == 0 {
            continue;
        }
        let target = req_line.split_whitespace().nth(1).unwrap_or("/");
        if !target.starts_with("/callback") {
            let _ = write_half
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            continue;
        }

        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params = parse_query(query);
        let ok = params.contains_key("code") && !params.contains_key("error");
        let body = if ok {
            "<!doctype html><html><body style=\"font-family:system-ui;padding:2rem\"><h2>Starness MCP login complete</h2><p>You can close this tab and return to your terminal.</p></body></html>"
        } else {
            "<!doctype html><html><body style=\"font-family:system-ui;padding:2rem\"><h2>Starness MCP login failed</h2><p>Check your terminal for details.</p></body></html>"
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = write_half.write_all(resp.as_bytes()).await;
        let _ = write_half.flush().await;

        return Ok(OAuthCallbackParams {
            code: params.get("code").cloned(),
            state: params.get("state").cloned(),
            iss: params.get("iss").cloned(),
            error: params.get("error").cloned(),
            error_description: params.get("error_description").cloned(),
        });
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mcp_url_trims_trailing_slashes_and_whitespace() {
        assert_eq!(
            normalize_mcp_url("  https://mcp.linear.app/mcp/  "),
            "https://mcp.linear.app/mcp"
        );
    }

    #[test]
    fn scoped_keychain_account_prefixes_machine_id_when_present() {
        assert_eq!(
            scoped_keychain_account(None, "https://mcp.linear.app/mcp"),
            "https://mcp.linear.app/mcp"
        );
        assert_eq!(
            scoped_keychain_account(Some("issue_autopilot"), "https://mcp.linear.app/mcp"),
            "issue_autopilot/https://mcp.linear.app/mcp"
        );
        assert_eq!(
            scoped_keychain_account(Some("  "), "OPENAI_API_KEY"),
            "OPENAI_API_KEY"
        );
    }

    #[test]
    fn keychain_store_save_registers_refreshed_access_and_refresh_tokens() {
        let _guard = crate::builtins::secrets::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mock_path = std::env::temp_dir().join(format!(
            "starness_oauth_mock_{}_{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let prev = std::env::var_os(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV);
        // SAFETY: serialized by TEST_ENV_LOCK.
        unsafe {
            std::env::set_var(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV, &mock_path);
        }

        let exec = ExecCtx::empty();
        let store = KeychainCredentialStore::for_resolved_scope(
            "https://mcp.example.com/mcp",
            CredentialScope::Machine("my_machine".to_owned()),
            None,
            Some(exec.clone()),
        );
        let creds: StoredCredentials = serde_json::from_value(serde_json::json!({
            "client_id": "client-1",
            "token_response": {
                "access_token": "acc_refreshed_secret_111",
                "token_type": "bearer",
                "refresh_token": "ref_refreshed_secret_222"
            },
            "granted_scopes": ["read"]
        }))
        .expect("deserialize StoredCredentials");

        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(store.save(creds))
            .expect("save credentials");
        assert_eq!(
            store.write_account(),
            "my_machine/https://mcp.example.com/mcp"
        );

        let scrubbed = exec.scrub_text(
            "access=acc_refreshed_secret_111 refresh=ref_refreshed_secret_222",
        );
        assert_eq!(
            scrubbed,
            "access=<secret:MCP_OAUTH_TOKEN> refresh=<secret:MCP_OAUTH_REFRESH_TOKEN>"
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV, v),
                None => std::env::remove_var(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV),
            }
        }
        let _ = std::fs::remove_file(&mock_path);
    }

    #[test]
    fn maybe_build_oauth_manager_handles_broken_mock_keychain_file_gracefully() {
        let _guard = crate::builtins::secrets::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let broken_path = std::env::temp_dir().join(format!(
            "starness_broken_oauth_kc_{}_{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&broken_path, "{ not valid json !!!").expect("write broken keychain file");
        let prev = std::env::var_os(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV);
        // SAFETY: serialized by TEST_ENV_LOCK.
        unsafe {
            std::env::set_var(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV, &broken_path);
        }

        let hub = Arc::new(crate::trace::TraceHub::new(
            "oauth_broken_kc",
            std::collections::HashMap::new(),
        ));
        let exec = ExecCtx::new(
            Some(Arc::clone(&hub)),
            Some(crate::exec_ctx::InvokeMeta {
                invoke_id: "inv_mcp".to_owned(),
                state: "call".to_owned(),
                src: "__starness_builtin_mcp__".to_owned(),
                ordinal: 0,
                branch_name: None,
            }),
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let res = rt.block_on(maybe_build_oauth_manager("https://mcp.example.com/mcp", &exec));

        unsafe {
            match prev {
                Some(v) => std::env::set_var(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV, v),
                None => std::env::remove_var(crate::builtins::secrets::KEYCHAIN_MOCK_FILE_ENV),
            }
        }
        let _ = std::fs::remove_file(&broken_path);

        let mgr = res.expect("broken keychain must not fail unauthenticated MCP");
        assert!(mgr.is_none(), "expected Ok(None) when keychain is unavailable");
        let progress_logs: Vec<String> = hub
            .history()
            .into_iter()
            .filter_map(|r| match r.event {
                crate::trace::TraceEvent::ServiceProgress { chunk, .. } => Some(chunk),
                _ => None,
            })
            .collect();
        assert!(
            progress_logs
                .iter()
                .any(|c| c.contains("keychain unavailable")),
            "expected keychain unavailable progress log, got: {progress_logs:?}"
        );
    }
}
