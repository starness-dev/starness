//! Secret resolution for `channels.toml` values.
//!
//! Supported syntax:
//! - `${ENV_VAR}` — reads `ENV_VAR` from the process environment, falling back
//!   to the machine-scoped Starness OS Keychain (`service = "starness"`) if unset.
//! - `env:ENV_VAR` — reads `ENV_VAR` strictly from the process environment.
//! - `keychain:KEY_NAME` — reads `<machine>/KEY_NAME` strictly from the OS Keychain
//!   (`starness secrets set --machine <machine> KEY_NAME`). Does **not** silently fall
//!   back to unscoped global entries.
//! - `keychain:global:KEY_NAME` — explicitly opts into an unscoped global Keychain
//!   entry (`starness secrets set KEY_NAME`).
//! - Any other string — returned as-is (trimmed) for non-secret settings or
//!   explicit literals in tests.

use anyhow::{Context, Result, bail};
use secrecy::{ExposeSecret, SecretString};
use std::collections::HashMap;

pub const KEYCHAIN_SERVICE: &str = "starness";

/// Resolves the exact OS Keychain account name for `key` under an optional `machine_id`.
///
/// - `global:KEY` → `KEY` (explicit opt-in to unscoped/global entry)
/// - `other_machine/KEY` → `other_machine/KEY` (explicitly scoped)
/// - `KEY` with `machine_id = Some(m)` → `<m>/KEY` (strictly machine-scoped, no global fallback)
/// - `KEY` with `machine_id = None` → `KEY`
pub fn resolve_keychain_account(machine_id: Option<&str>, key: &str) -> String {
    let trimmed = key.trim();
    if let Some(global_key) = trimmed.strip_prefix("global:") {
        return global_key.trim().to_owned();
    }
    if trimmed.contains('/') {
        return trimmed.to_owned();
    }
    match machine_id.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!("{m}/{trimmed}"),
        None => trimmed.to_owned(),
    }
}

/// Resolves secret references using env vars and the OS Keychain.
pub trait SecretResolver: Send + Sync {
    fn machine_id(&self) -> Option<&str> {
        None
    }
    fn get_env(&self, name: &str) -> Option<String>;
    fn get_keychain(&self, name: &str) -> Result<Option<SecretString>>;
}

/// Default production resolver backed by `std::env` and the `starness` OS Keychain.
/// When `machine_id` is set, Keychain lookups strictly check `<machine_id>/<KEY>`
/// (matching `starness secrets set --machine <id> <KEY>`) with no silent fallback
/// to global entries unless explicitly requested via `keychain:global:<KEY>`.
#[derive(Debug, Default)]
pub struct SystemSecretResolver {
    pub machine_id: Option<String>,
}

impl SystemSecretResolver {
    pub fn for_machine(machine_id: impl Into<String>) -> Self {
        let m = machine_id.into();
        let trimmed = m.trim().to_owned();
        Self {
            machine_id: if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            },
        }
    }

    fn read_keychain_entry(account: &str) -> Result<Option<SecretString>> {
        let entry = keyring::Entry::new(KEYCHAIN_SERVICE, account).with_context(|| {
            format!("failed opening OS keychain entry `{KEYCHAIN_SERVICE}/{account}`")
        })?;
        match entry.get_password() {
            Ok(pw) if !pw.is_empty() => Ok(Some(SecretString::new(pw.into()))),
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "failed reading secret `{account}` from OS keychain (`{KEYCHAIN_SERVICE}`): {err}"
            )),
        }
    }
}

impl SecretResolver for SystemSecretResolver {
    fn machine_id(&self) -> Option<&str> {
        self.machine_id.as_deref()
    }

    fn get_env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }

    fn get_keychain(&self, name: &str) -> Result<Option<SecretString>> {
        let account = resolve_keychain_account(self.machine_id.as_deref(), name);
        Self::read_keychain_entry(&account)
    }
}

/// In-memory secret resolver for deterministic unit and integration tests.
#[derive(Debug, Default)]
pub struct MemorySecretResolver {
    pub machine_id: Option<String>,
    pub env: HashMap<String, String>,
    pub keychain: HashMap<String, String>,
}

impl SecretResolver for MemorySecretResolver {
    fn machine_id(&self) -> Option<&str> {
        self.machine_id.as_deref()
    }

    fn get_env(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned().filter(|v| !v.is_empty())
    }

    fn get_keychain(&self, name: &str) -> Result<Option<SecretString>> {
        let account = resolve_keychain_account(self.machine_id.as_deref(), name);
        Ok(self
            .keychain
            .get(&account)
            .filter(|v| !v.is_empty())
            .cloned()
            .map(|v| SecretString::new(v.into())))
    }
}

fn missing_keychain_hint(machine_id: Option<&str>, key: &str) -> String {
    let trimmed = key.trim();
    if let Some(global_key) = trimmed.strip_prefix("global:") {
        return format!("starness secrets set {}", global_key.trim());
    }
    if let Some((m, k)) = trimmed.split_once('/') {
        return format!("starness secrets set --machine {} {}", m.trim(), k.trim());
    }
    match machine_id.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!("starness secrets set --machine {m} {trimmed}"),
        None => format!("starness secrets set {trimmed}"),
    }
}

/// Resolve a single config value that may contain `${VAR}`, `env:VAR`, or `keychain:KEY`.
pub fn resolve_secret(raw: &str, resolver: &dyn SecretResolver) -> Result<SecretString> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("secret value is empty");
    }

    if let Some(var) = trimmed
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    {
        let key = var.trim();
        if let Some(val) = resolver.get_env(key) {
            return Ok(SecretString::new(val.into()));
        }
        if let Some(val) = resolver.get_keychain(key)? {
            return Ok(val);
        }
        let hint = missing_keychain_hint(resolver.machine_id(), key);
        bail!("secret `{key}` not found in environment or OS keychain (`{hint}`)");
    }

    if let Some(var) = trimmed.strip_prefix("env:") {
        let key = var.trim();
        return resolver
            .get_env(key)
            .map(|v| SecretString::new(v.into()))
            .with_context(|| format!("environment variable `{key}` is not set"));
    }

    if let Some(key_name) = trimmed.strip_prefix("keychain:") {
        let key = key_name.trim();
        let hint = missing_keychain_hint(resolver.machine_id(), key);
        return resolver
            .get_keychain(key)?
            .with_context(|| format!("secret `{key}` not found in OS keychain (`{hint}`)"));
    }

    Ok(SecretString::new(trimmed.to_owned().into()))
}

/// Convenience helper returning an owned `String` for channel constructors that
/// accept `String` tokens.
pub fn resolve_secret_string(raw: &str, resolver: &dyn SecretResolver) -> Result<String> {
    Ok(resolve_secret(raw, resolver)?.expose_secret().to_owned())
}

/// Resolve an optional secret reference.
pub fn resolve_opt_secret(
    raw: Option<&str>,
    resolver: &dyn SecretResolver,
) -> Result<Option<String>> {
    match raw {
        Some(v) if !v.trim().is_empty() => Ok(Some(resolve_secret_string(v, resolver)?)),
        _ => Ok(None),
    }
}
