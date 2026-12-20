use std::fmt;

use serde::{Deserialize, Serialize};

/// Default OS keychain service namespace used when a secret omits `service`.
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "starness";

/// Backing storage mechanism for a late-bound `@starness/secrets` descriptor.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum SecretSource {
    #[default]
    Env,
    File,
    #[serde(alias = "keyring")]
    Keychain,
}

impl SecretSource {
    /// Parses a secret source string (accepting the legacy `"keyring"` alias as [`Self::Keychain`]).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "env" => Ok(Self::Env),
            "file" => Ok(Self::File),
            "keychain" | "keyring" => Ok(Self::Keychain),
            other => Err(format!(
                "unsupported secret source `{other}` (expected `env`, `file`, or `keychain`)"
            )),
        }
    }

    /// Canonical lowercase identifier (`"env"`, `"file"`, or `"keychain"`).
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::File => "file",
            Self::Keychain => "keychain",
        }
    }
}

impl fmt::Display for SecretSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical typed representation of a `$starness_secret` descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SecretRef {
    #[serde(default)]
    pub source: SecretSource,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub optional: bool,
}

impl SecretRef {
    /// Effective OS keychain service namespace, defaulting to [`DEFAULT_KEYCHAIN_SERVICE`].
    pub fn effective_service(&self) -> &str {
        self.service
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_KEYCHAIN_SERVICE)
    }
}

/// Scope namespace for OS Keychain credential entries.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CredentialScope {
    Global,
    Machine(String),
    Channel(String),
}

impl CredentialScope {
    /// Constructs a [`Self::Machine`] scope when `machine_id` is non-empty, or [`Self::Global`].
    pub fn from_machine_id(machine_id: Option<&str>) -> Self {
        match machine_id.map(str::trim).filter(|m| !m.is_empty()) {
            Some(id) => Self::Machine(id.to_owned()),
            None => Self::Global,
        }
    }

    /// Constructs a validated [`Self::Channel`] scope.
    pub fn from_channel_id(channel_id: &str) -> Result<Self, String> {
        let trimmed = channel_id.trim();
        if trimmed.is_empty() {
            return Err("channel credential scope must not be empty".to_owned());
        }
        Ok(Self::Channel(trimmed.to_owned()))
    }

    pub fn is_global(&self) -> bool {
        matches!(self, Self::Global)
    }

    /// Returns the OS Keychain account key for `key` within this scope.
    /// Preserves the `<machine>/<key>` and `<key>` account format for backward compatibility.
    pub fn keychain_account(&self, key: &str) -> String {
        let trimmed_key = key.trim();
        match self {
            Self::Global => trimmed_key.to_owned(),
            Self::Machine(id) => format!("{}/{trimmed_key}", id.trim()),
            Self::Channel(id) => format!("channel:{}/{trimmed_key}", id.trim()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_source_parses_and_normalizes_keyring_alias() {
        assert_eq!(SecretSource::parse("ENV").unwrap(), SecretSource::Env);
        assert_eq!(SecretSource::parse(" file ").unwrap(), SecretSource::File);
        assert_eq!(
            SecretSource::parse("keychain").unwrap(),
            SecretSource::Keychain
        );
        assert_eq!(
            SecretSource::parse("keyring").unwrap(),
            SecretSource::Keychain
        );
        assert!(SecretSource::parse("vault").is_err());

        let de: SecretSource = serde_json::from_str("\"keyring\"").unwrap();
        assert_eq!(de, SecretSource::Keychain);
        assert_eq!(serde_json::to_string(&de).unwrap(), "\"keychain\"");
    }

    #[test]
    fn credential_scope_preserves_keychain_account_format() {
        assert_eq!(
            CredentialScope::Global.keychain_account("API_KEY"),
            "API_KEY"
        );
        assert_eq!(
            CredentialScope::from_machine_id(Some("  ")).keychain_account("API_KEY"),
            "API_KEY"
        );
        assert_eq!(
            CredentialScope::from_machine_id(Some("issue_autopilot"))
                .keychain_account("https://mcp.linear.app/mcp"),
            "issue_autopilot/https://mcp.linear.app/mcp"
        );
        assert_eq!(
            CredentialScope::from_channel_id("slack-prod")
                .unwrap()
                .keychain_account("BOT_TOKEN"),
            "channel:slack-prod/BOT_TOKEN"
        );
        assert!(CredentialScope::from_channel_id("   ").is_err());
    }
}
