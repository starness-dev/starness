//! Secret resolution for `channels.toml` values.
//!
//! Supported syntax:
//! - `${ENV_VAR}` — reads `ENV_VAR` from the process environment, falling back
//!   to the Starness OS Keychain (`service = "starness"`) if unset.
//! - `env:ENV_VAR` — reads `ENV_VAR` strictly from the process environment.
//! - `keychain:KEY_NAME` — reads `KEY_NAME` strictly from the OS Keychain
//!   (`starness secrets set KEY_NAME`).
//! - Any other string — returned as-is (trimmed) for non-secret settings or
//!   explicit literals in tests.

use anyhow::{Context, Result, bail};
use secrecy::{ExposeSecret, SecretString};
use std::collections::HashMap;

pub const KEYCHAIN_SERVICE: &str = "starness";

/// Resolves secret references using env vars and the OS Keychain.
pub trait SecretResolver: Send + Sync {
    fn get_env(&self, name: &str) -> Option<String>;
    fn get_keychain(&self, name: &str) -> Result<Option<SecretString>>;
}

/// Default production resolver backed by `std::env` and the `starness` OS Keychain.
#[derive(Debug, Default)]
pub struct SystemSecretResolver;

impl SecretResolver for SystemSecretResolver {
    fn get_env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }

    fn get_keychain(&self, name: &str) -> Result<Option<SecretString>> {
        let entry = keyring::Entry::new(KEYCHAIN_SERVICE, name)
            .with_context(|| format!("failed opening OS keychain entry `{KEYCHAIN_SERVICE}/{name}`"))?;
        match entry.get_password() {
            Ok(pw) if !pw.is_empty() => Ok(Some(SecretString::new(pw.into()))),
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "failed reading secret `{name}` from OS keychain (`{KEYCHAIN_SERVICE}`): {err}"
            )),
        }
    }
}

/// In-memory secret resolver for deterministic unit and integration tests.
#[derive(Debug, Default)]
pub struct MemorySecretResolver {
    pub env: HashMap<String, String>,
    pub keychain: HashMap<String, String>,
}

impl SecretResolver for MemorySecretResolver {
    fn get_env(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned().filter(|v| !v.is_empty())
    }

    fn get_keychain(&self, name: &str) -> Result<Option<SecretString>> {
        Ok(self
            .keychain
            .get(name)
            .filter(|v| !v.is_empty())
            .cloned()
            .map(|v| SecretString::new(v.into())))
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
        bail!(
            "secret `{key}` not found in environment or OS keychain (`starness secrets set {key}`)"
        );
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
        return resolver
            .get_keychain(key)?
            .with_context(|| format!("secret `{key}` not found in OS keychain (`starness secrets set {key}`)"));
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
