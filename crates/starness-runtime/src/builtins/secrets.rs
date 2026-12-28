//! Late-bound secret resolution (`env`, `file`, OS `keychain`), trace redaction, and
//! `Zeroize`-backed error scrubbing for `@starness/secrets`.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, bail};
use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use starness_ir::{CredentialScope, SECRET_MARKER_KEY, SecretSource};

use crate::exec_ctx::ExecCtx;

/// Default OS keychain service namespace used when `secret(..., source = "keychain")` omits `service`.
pub const DEFAULT_KEYCHAIN_SERVICE: &str = starness_ir::DEFAULT_KEYCHAIN_SERVICE;

/// OS keychain service namespace used for MCP OAuth 2.1 credentials (`starness auth login`).
pub const MCP_OAUTH_KEYCHAIN_SERVICE: &str = "starness.mcp.oauth";

/// Formats a Keychain account name, prefixing `<machine_id>/` when scoped to a specific machine.
pub fn scoped_keychain_account(machine_id: Option<&str>, key: &str) -> String {
    CredentialScope::from_machine_id(machine_id).keychain_account(key)
}

/// Optional JSON file override (`{"<service>:<name>": "<secret>"}`) enabling headless CI and
/// integration tests to exercise `source = "keychain"` without triggering OS Keychain modal dialogs.
pub const KEYCHAIN_MOCK_FILE_ENV: &str = "STARNESS_KEYCHAIN_MOCK_FILE";

/// Deserialized payload inside `{"$starness_secret": { ... }}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SecretDescriptor {
    #[serde(default)]
    pub source: SecretSource,
    pub name: String,
    #[serde(default = "default_keychain_service")]
    pub service: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub optional: bool,
}

fn default_keychain_service() -> String {
    DEFAULT_KEYCHAIN_SERVICE.to_owned()
}

/// Parses a `serde_json::Value` as a [`SecretDescriptor`] if it is a `{"$starness_secret": ...}` marker.
pub fn parse_secret_descriptor(val: &Value) -> anyhow::Result<Option<SecretDescriptor>> {
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    let Some(raw_inner) = obj.get(SECRET_MARKER_KEY) else {
        return Ok(None);
    };
    let desc: SecretDescriptor = serde_json::from_value(raw_inner.clone())
        .context("malformed `$starness_secret` descriptor")?;
    Ok(Some(desc))
}

/// Replaces every `{"$starness_secret": {"name": NAME, ...}}` object in `val` with `"<secret:NAME>"`.
pub fn redact_secret_descriptors(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            if let Some(inner) = map.get(SECRET_MARKER_KEY) {
                let name = inner
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("REDACTED");
                return Value::String(format!("<secret:{name}>"));
            }
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), redact_secret_descriptors(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(redact_secret_descriptors).collect())
        }
        other => other.clone(),
    }
}

/// Tracks resolved secret values in `ZeroizeOnDrop` [`SecretString`]s during a service invocation
/// so error strings and traces scrub raw secret material before surfacing it to callers or logs.
#[derive(Debug, Default, Clone)]
pub struct SecretScrubber {
    /// `(raw_secret_value, "<secret:NAME>")`, kept ordered longest-first.
    entries: Vec<(SecretString, String)>,
    exec: Option<ExecCtx>,
}

impl SecretScrubber {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a scrubber wired to `exec` so resolved secrets register redactions and
    /// scope OS keychain lookups to `exec.machine_id()`.
    pub fn with_exec(exec: &ExecCtx) -> Self {
        Self {
            entries: Vec::new(),
            exec: Some(exec.clone()),
        }
    }

    fn machine_id(&self) -> Option<&str> {
        self.exec.as_ref().and_then(ExecCtx::machine_id)
    }

    /// Registers a resolved raw secret value under `name` (`<secret:name>`) both locally and on
    /// the attached [`ExecCtx`] if present.
    pub fn register(&mut self, name: &str, raw_secret: &SecretString) {
        if raw_secret.expose_secret().is_empty() {
            return;
        }
        let placeholder = format!("<secret:{name}>");
        if let Some(exec) = &self.exec {
            exec.register_secret_redaction(raw_secret.clone(), &placeholder);
        }
        if self
            .entries
            .iter()
            .any(|(needle, _)| needle.expose_secret() == raw_secret.expose_secret())
        {
            return;
        }
        self.entries.push((raw_secret.clone(), placeholder));
        self.entries
            .sort_by_key(|a| std::cmp::Reverse(a.0.expose_secret().len()));
    }

    /// Replaces any registered raw secret value in `input` with `<secret:NAME>`.
    pub fn scrub_str(&self, input: &str) -> String {
        scrub_with_entries(input, &self.entries)
    }

    /// Scrubs any registered raw secret values from an `anyhow::Result<T>` error message.
    pub fn scrub_result<T>(&self, res: anyhow::Result<T>) -> anyhow::Result<T> {
        if self.entries.is_empty() {
            return res;
        }
        res.map_err(|err| {
            let formatted = format!("{err:#}");
            anyhow::anyhow!("{}", self.scrub_str(&formatted))
        })
    }

    /// Scrubs registered secret values from both `Ok(Value)` and `Err` outcomes.
    pub fn scrub_outcome(&self, res: anyhow::Result<Value>) -> anyhow::Result<Value> {
        scrub_outcome_with_entries(res, &self.entries)
    }
}

pub(crate) fn scrub_outcome_with_entries(
    res: anyhow::Result<Value>,
    entries: &[(SecretString, String)],
) -> anyhow::Result<Value> {
    match res {
        Ok(val) => Ok(scrub_json_with_entries(&val, entries)),
        Err(err) if entries.is_empty() => Err(err),
        Err(err) => {
            let formatted = format!("{err:#}");
            Err(anyhow::anyhow!("{}", scrub_with_entries(&formatted, entries)))
        }
    }
}

pub(crate) fn scrub_with_entries(input: &str, entries: &[(SecretString, String)]) -> String {
    if entries.is_empty() || input.is_empty() {
        return input.to_owned();
    }
    let mut current = input.to_owned();
    for (needle, replacement) in entries {
        let secret_str = needle.expose_secret();
        if !secret_str.is_empty() && current.contains(secret_str) {
            current = current.replace(secret_str, replacement);
        }
    }
    current
}

pub(crate) fn scrub_json_with_entries(val: &Value, entries: &[(SecretString, String)]) -> Value {
    let redacted = redact_secret_descriptors(val);
    if entries.is_empty() {
        return redacted;
    }
    scrub_json_inner(redacted, entries)
}

fn scrub_json_inner(val: Value, entries: &[(SecretString, String)]) -> Value {
    match val {
        Value::String(s) => Value::String(scrub_with_entries(&s, entries)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| scrub_json_inner(v, entries))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k, scrub_json_inner(v, entries));
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Stores a secret in the OS Keychain (macOS Keychain, Windows Credential Manager, or Linux Secret Service).
pub fn keychain_set(service: &str, name: &str, value: &SecretString) -> anyhow::Result<()> {
    let svc = normalize_service(service)?;
    let key = normalize_name(name)?;
    if let Some(mock_path) = mock_keychain_path() {
        let mut map = read_mock_keychain(&mock_path)?;
        map.insert(format!("{svc}:{key}"), value.expose_secret().to_owned());
        return write_mock_keychain(&mock_path, &map);
    }
    let entry = keyring::Entry::new(svc, key)
        .with_context(|| format!("failed opening OS keychain entry `{svc}/{key}`"))?;
    entry
        .set_password(value.expose_secret())
        .with_context(|| format!("failed storing secret `{key}` in OS keychain (`{svc}`)"))
}

/// Deletes a secret from the OS Keychain, returning `Ok(true)` if it existed or `Ok(false)` if not found.
pub fn keychain_delete(service: &str, name: &str) -> anyhow::Result<bool> {
    let svc = normalize_service(service)?;
    let key = normalize_name(name)?;
    if let Some(mock_path) = mock_keychain_path() {
        let mut map = read_mock_keychain(&mock_path)?;
        let removed = map.remove(&format!("{svc}:{key}")).is_some();
        write_mock_keychain(&mock_path, &map)?;
        return Ok(removed);
    }
    let entry = keyring::Entry::new(svc, key)
        .with_context(|| format!("failed opening OS keychain entry `{svc}/{key}`"))?;
    match entry.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(err) => Err(anyhow::anyhow!(
            "failed deleting secret `{key}` from OS keychain (`{svc}`): {err}"
        )),
    }
}

/// Checks whether `(service, name)` exists in the OS Keychain without exposing its plaintext value.
pub fn keychain_exists(service: &str, name: &str) -> anyhow::Result<bool> {
    Ok(keychain_get_optional(service, name)?.is_some())
}

/// Looks up a secret in the OS Keychain, checking `<machine_id>/<name>` first (when `machine_id`
/// is provided) and falling back to the global `<name>` entry.
pub fn keychain_get_scoped(
    service: &str,
    name: &str,
    machine_id: Option<&str>,
) -> anyhow::Result<Option<SecretString>> {
    Ok(keychain_get_scoped_with_scope(service, name, machine_id)?.map(|(_, secret)| secret))
}

/// Looks up a secret in the OS Keychain and returns the exact [`CredentialScope`] that matched.
pub fn keychain_get_scoped_with_scope(
    service: &str,
    name: &str,
    machine_id: Option<&str>,
) -> anyhow::Result<Option<(CredentialScope, SecretString)>> {
    let scope = CredentialScope::from_machine_id(machine_id);
    if !scope.is_global() {
        let scoped = scope.keychain_account(name);
        if let Some(found) = keychain_get_optional(service, &scoped)? {
            return Ok(Some((scope, found)));
        }
    }
    Ok(keychain_get_optional(service, name)?.map(|found| (CredentialScope::Global, found)))
}

/// Reads an optional secret from the OS Keychain (or `STARNESS_KEYCHAIN_MOCK_FILE` in tests).
pub fn keychain_get_optional(service: &str, name: &str) -> anyhow::Result<Option<SecretString>> {
    let svc = normalize_service(service)?;
    let key = normalize_name(name)?;
    if let Some(mock_path) = mock_keychain_path() {
        let map = read_mock_keychain(&mock_path)?;
        return Ok(map
            .get(&format!("{svc}:{key}"))
            .filter(|s| !s.is_empty())
            .cloned()
            .map(SecretString::from));
    }
    let entry = keyring::Entry::new(svc, key)
        .with_context(|| format!("failed opening OS keychain entry `{svc}/{key}`"))?;
    match entry.get_password() {
        Ok(pw) if !pw.is_empty() => Ok(Some(SecretString::from(pw))),
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(anyhow::anyhow!(
            "failed reading secret `{key}` from OS keychain (`{svc}`): {err}"
        )),
    }
}

fn normalize_service(service: &str) -> anyhow::Result<&str> {
    let trimmed = service.trim();
    if trimmed.is_empty() {
        bail!("keychain `service` must not be empty");
    }
    Ok(trimmed)
}

fn normalize_name(name: &str) -> anyhow::Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("secret `name` must not be empty");
    }
    Ok(trimmed)
}

fn mock_keychain_path() -> Option<std::path::PathBuf> {
    std::env::var(KEYCHAIN_MOCK_FILE_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
}

fn read_mock_keychain(path: &Path) -> anyhow::Result<HashMap<String, String>> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed reading mock keychain `{}`", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(HashMap::new());
    }
    serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in mock keychain `{}`", path.display()))
}

fn write_mock_keychain(path: &Path, map: &HashMap<String, String>) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(map)?;
    std::fs::write(path, bytes)?;
    Ok(())
}

enum SecretLookupResult {
    Found {
        via: &'static str,
        secret: SecretString,
    },
    Missing {
        hint: String,
        error: String,
    },
    KeychainUnavailable {
        reason: String,
        error: String,
    },
    Invalid(String),
}

fn effective_keychain_service(service: &str) -> &str {
    let trimmed = service.trim();
    if trimmed.is_empty() {
        DEFAULT_KEYCHAIN_SERVICE
    } else {
        trimmed
    }
}

fn lookup_secret_value(
    source: SecretSource,
    name: &str,
    service: &str,
    machine_id: Option<&str>,
) -> SecretLookupResult {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return SecretLookupResult::Invalid("secret descriptor `name` must not be empty".to_owned());
    }
    let effective_service = effective_keychain_service(service);

    match source {
        SecretSource::Env => match std::env::var(trimmed_name) {
            Ok(v) if !v.is_empty() => SecretLookupResult::Found {
                via: "env",
                secret: SecretString::from(v),
            },
            Ok(_) | Err(std::env::VarError::NotPresent) => {
                match keychain_get_scoped_with_scope(effective_service, trimmed_name, machine_id) {
                    Ok(Some((_, sec))) => SecretLookupResult::Found {
                        via: "keychain",
                        secret: sec,
                    },
                    Ok(None) => SecretLookupResult::Missing {
                        hint: format!(
                            "export {trimmed_name}=... or run `starness secrets set {trimmed_name}`"
                        ),
                        error: format!(
                            "missing required secret `{trimmed_name}`: environment variable `{trimmed_name}` is not set and no OS keychain entry was found (run `starness secrets set {trimmed_name}`)"
                        ),
                    },
                    Err(err) => {
                        let reason = format!("{err:#}");
                        SecretLookupResult::KeychainUnavailable {
                            error: format!(
                                "missing required secret `{trimmed_name}`: environment variable `{trimmed_name}` is not set and OS keychain is unavailable ({reason})"
                            ),
                            reason,
                        }
                    }
                }
            }
            Err(std::env::VarError::NotUnicode(_)) => SecretLookupResult::Invalid(format!(
                "secret `{trimmed_name}`: environment variable `{trimmed_name}` is not valid UTF-8"
            )),
        },
        SecretSource::File => match std::fs::read_to_string(trimmed_name) {
            Ok(contents) => {
                let trimmed = contents.trim_end_matches(['\r', '\n']).to_owned();
                if trimmed.is_empty() {
                    SecretLookupResult::Missing {
                        hint: format!("secret file `{trimmed_name}` exists but is empty"),
                        error: format!(
                            "missing required secret `{trimmed_name}`: file `{trimmed_name}` is empty"
                        ),
                    }
                } else {
                    SecretLookupResult::Found {
                        via: "file",
                        secret: SecretString::from(trimmed),
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => SecretLookupResult::Missing {
                hint: format!("create non-empty secret file `{trimmed_name}`"),
                error: format!("failed reading secret file `{trimmed_name}`: {err}"),
            },
            Err(err) => SecretLookupResult::Invalid(format!(
                "failed reading secret file `{trimmed_name}`: {err}"
            )),
        },
        SecretSource::Keychain => {
            match keychain_get_scoped_with_scope(effective_service, trimmed_name, machine_id) {
                Ok(Some((_, sec))) => SecretLookupResult::Found {
                    via: "keychain",
                    secret: sec,
                },
                Ok(None) => {
                    let hint = if effective_service == DEFAULT_KEYCHAIN_SERVICE {
                        format!("run `starness secrets set {trimmed_name}`")
                    } else {
                        format!(
                            "run `starness secrets set --service {effective_service} {trimmed_name}`"
                        )
                    };
                    SecretLookupResult::Missing {
                        hint,
                        error: format!(
                            "missing required secret `{trimmed_name}`: no entry found in OS keychain for service `{effective_service}` (run `starness secrets set {trimmed_name}`)"
                        ),
                    }
                }
                Err(err) => {
                    let reason = format!("{err:#}");
                    SecretLookupResult::KeychainUnavailable {
                        error: reason.clone(),
                        reason,
                    }
                }
            }
        }
    }
}

/// Resolves a single [`SecretDescriptor`] from `env`, `file`, or OS `keychain` into a
/// `ZeroizeOnDrop` [`SecretString`], returning `Ok(None)` when missing/empty and `optional == true`.
pub fn resolve_secret_descriptor(
    desc: &SecretDescriptor,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<Option<SecretString>> {
    let raw = match lookup_secret_value(desc.source, &desc.name, &desc.service, scrubber.machine_id()) {
        SecretLookupResult::Found { secret, .. } => secret,
        SecretLookupResult::Missing { .. } if desc.optional => return Ok(None),
        SecretLookupResult::Missing { error, .. } => bail!("{error}"),
        SecretLookupResult::KeychainUnavailable { .. }
            if desc.optional && desc.source == SecretSource::Env =>
        {
            return Ok(None);
        }
        SecretLookupResult::KeychainUnavailable { error, .. } => bail!("{error}"),
        SecretLookupResult::Invalid(msg) => bail!("{msg}"),
    };

    scrubber.register(desc.name.trim(), &raw);
    if desc.prefix.is_empty() {
        Ok(Some(raw))
    } else {
        Ok(Some(SecretString::from(format!(
            "{}{}",
            desc.prefix,
            raw.expose_secret()
        ))))
    }
}

/// Resolves an optional field holding a literal string, a `secret(...)` descriptor, or `None`.
pub fn resolve_optional_secret_value(
    val: Option<&Value>,
    field_label: &str,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<Option<SecretString>> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        return Ok(Some(SecretString::from(trimmed.to_owned())));
    }
    if let Some(desc) = parse_secret_descriptor(v)? {
        return resolve_secret_descriptor(&desc, scrubber);
    }
    bail!("expected string, `secret(...)`, or `None` for `{field_label}`, got `{v}`")
}

/// Resolves a `dict[str, str | Secret]` JSON map (`headers` or `env`) into `SecretString` values,
/// omitting entries whose `optional = True` secret is unset.
pub fn resolve_secret_string_map(
    map: Option<&Map<String, Value>>,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<IndexMap<String, SecretString>> {
    let Some(entries) = map else {
        return Ok(IndexMap::new());
    };
    let mut out = IndexMap::with_capacity(entries.len());
    for (k, v) in entries {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), SecretString::from(s.to_owned()));
        } else if let Some(desc) = parse_secret_descriptor(v)? {
            if let Some(resolved) = resolve_secret_descriptor(&desc, scrubber)? {
                out.insert(k.clone(), resolved);
            }
        } else {
            bail!("expected string or `secret(...)` value for key `{k}`, got `{v}`");
        }
    }
    Ok(out)
}

/// Recursively resolves any `$starness_secret` descriptors inside an arbitrary JSON value
/// (e.g. HTTP `json` payload or MCP `arguments`). Optional missing secrets resolve to `null`.
pub fn resolve_secrets_in_value(
    val: &Value,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<Value> {
    if let Some(desc) = parse_secret_descriptor(val)? {
        return match resolve_secret_descriptor(&desc, scrubber)? {
            Some(s) => Ok(Value::String(s.expose_secret().to_owned())),
            None => Ok(Value::Null),
        };
    }
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), resolve_secrets_in_value(v, scrubber)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(resolve_secrets_in_value(item, scrubber)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

/// Resolves a string, a `secret(...)` descriptor, or a template list `[str | Secret]`
/// into a single `ZeroizeOnDrop` [`SecretString`] and its redacted display representation.
pub fn resolve_secret_template(
    val: &Value,
    field_label: &str,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<(SecretString, String)> {
    if let Some(s) = val.as_str() {
        return Ok((SecretString::from(s.to_owned()), s.to_owned()));
    }
    if let Some(desc) = parse_secret_descriptor(val)? {
        let placeholder = format!("<secret:{}>", desc.name.trim());
        let resolved = resolve_secret_descriptor(&desc, scrubber)?
            .unwrap_or_else(|| SecretString::from(String::new()));
        return Ok((resolved, placeholder));
    }
    if let Some(parts) = val.as_array() {
        let mut combined = String::new();
        let mut display = String::new();
        for (idx, part) in parts.iter().enumerate() {
            if let Some(s) = part.as_str() {
                combined.push_str(s);
                display.push_str(s);
            } else if let Some(desc) = parse_secret_descriptor(part)? {
                let placeholder = format!("<secret:{}>", desc.name.trim());
                if let Some(sec) = resolve_secret_descriptor(&desc, scrubber)? {
                    combined.push_str(sec.expose_secret());
                }
                display.push_str(&placeholder);
            } else {
                bail!(
                    "expected string or `secret(...)` at `{field_label}[{idx}]`, got `{part}`"
                );
            }
        }
        return Ok((SecretString::from(combined), display));
    }
    bail!(
        "expected string, `secret(...)`, or list of parts for `{field_label}`, got `{val}`"
    )
}

/// Result of checking whether a statically declared `@starness/secrets` requirement is available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretAvailability {
    /// Secret is available via `"env"`, `"keychain"`, or `"file"` (value is never exposed).
    Available { via: &'static str },
    /// Secret is missing, with a human-readable remediation hint.
    Missing { hint: String },
    /// OS keychain could not be accessed (e.g. locked, denied, or headless environment).
    KeychainUnavailable(String),
}

/// A required secret that failed pre-flight availability checks before execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingSecret {
    pub name: String,
    pub source: SecretSource,
    pub service: String,
    pub hint: String,
    pub implicit: bool,
}

/// Summary of a declared secret's configuration status without ever exposing its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChartSecretStatus {
    pub name: String,
    pub source: SecretSource,
    pub service: String,
    pub optional: bool,
    pub configured: bool,
}

/// Evaluates configuration availability for every deduplicated secret declared by a chart.
pub fn collect_secret_statuses(
    requirements: &[starness_starlark::SecretRequirement],
    machine_id: Option<&str>,
    gateway_configured: bool,
) -> Vec<ChartSecretStatus> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for req in requirements {
        if !seen.insert(req.name.clone()) {
            continue;
        }
        let configured = if req.implicit && gateway_configured && req.source == SecretSource::Env {
            true
        } else {
            matches!(
                check_secret_availability(req.source, &req.name, &req.service, machine_id),
                SecretAvailability::Available { .. }
            )
        };
        out.push(ChartSecretStatus {
            name: req.name.clone(),
            source: req.source,
            service: req.service.clone(),
            optional: req.optional,
            configured,
        });
    }
    out
}

/// Checks whether a secret is currently available without exposing its plaintext value.
/// Delegates directly to the same resolution ladder as [`resolve_secret_descriptor`].
pub fn check_secret_availability(
    source: SecretSource,
    name: &str,
    service: &str,
    machine_id: Option<&str>,
) -> SecretAvailability {
    match lookup_secret_value(source, name, service, machine_id) {
        SecretLookupResult::Found { via, secret: _ } => SecretAvailability::Available { via },
        SecretLookupResult::Missing { hint, .. } => SecretAvailability::Missing { hint },
        SecretLookupResult::KeychainUnavailable { reason, .. } => {
            SecretAvailability::KeychainUnavailable(reason)
        }
        SecretLookupResult::Invalid(msg) => SecretAvailability::Missing { hint: msg },
    }
}

/// Returns `true` when `STARNESS_AI_GATEWAY_URL` is configured in the process environment.
pub fn is_ai_gateway_configured() -> bool {
    crate::builtins::llm::GatewayEnvConfig::from_process_env()
        .base_url
        .is_some()
}

/// Checks every required (non-optional) secret in `requirements` and returns those that are missing.
///
/// When `gateway_configured` is `true`, implicit provider keys (`req.implicit && req.source == Env`)
/// are skipped because the AI gateway supplies them.
pub fn check_required_secrets_with_gateway(
    requirements: &[starness_starlark::SecretRequirement],
    machine_id: Option<&str>,
    gateway_configured: bool,
) -> Vec<MissingSecret> {
    let mut missing = Vec::new();
    for req in requirements {
        if req.optional {
            continue;
        }
        if req.implicit && gateway_configured && req.source == SecretSource::Env {
            continue;
        }
        match check_secret_availability(req.source, &req.name, &req.service, machine_id) {
            SecretAvailability::Available { .. } => {}
            SecretAvailability::Missing { hint } => {
                missing.push(MissingSecret {
                    name: req.name.clone(),
                    source: req.source,
                    service: req.service.clone(),
                    hint,
                    implicit: req.implicit,
                });
            }
            SecretAvailability::KeychainUnavailable(reason) => {
                missing.push(MissingSecret {
                    name: req.name.clone(),
                    source: req.source,
                    service: req.service.clone(),
                    hint: format!("OS keychain unavailable: {reason}"),
                    implicit: req.implicit,
                });
            }
        }
    }
    missing
}

/// Checks every required (non-optional) secret in `requirements` without gateway bypass.
pub fn check_required_secrets(
    requirements: &[starness_starlark::SecretRequirement],
    machine_id: Option<&str>,
) -> Vec<MissingSecret> {
    check_required_secrets_with_gateway(requirements, machine_id, false)
}

/// Pre-flight secret check executed before entering a statechart's initial state.
///
/// Fails fast with a formatted error listing each missing required secret and whether it is an
/// implicit provider key or an explicit `@starness/secrets` requirement.
pub fn preflight_check_chart_secrets(
    requirements: &[starness_starlark::SecretRequirement],
    machine_id: Option<&str>,
    gateway_configured: bool,
) -> anyhow::Result<()> {
    let missing = check_required_secrets_with_gateway(requirements, machine_id, gateway_configured);
    if missing.is_empty() {
        return Ok(());
    }
    let target = machine_id
        .map(|id| format!(" for machine `{id}`"))
        .unwrap_or_default();
    let mut details = format!("missing required secret(s){target}:");
    for sec in &missing {
        let kind = if sec.implicit {
            "implicit provider key"
        } else {
            "explicit secret"
        };
        details.push_str(&format!(
            "\n  - {} ({}, {kind}): {}",
            sec.name, sec.source, sec.hint
        ));
    }
    bail!("{details}");
}

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn redacts_secret_descriptors_and_scrubs_resolved_values_from_errors() {
        let raw_input = json!({
            "url": "https://api.example.com",
            "headers": {
                "Authorization": {
                    "$starness_secret": {
                        "source": "env",
                        "name": "EXAMPLE_TOKEN",
                        "prefix": "Bearer ",
                        "optional": false
                    }
                }
            }
        });

        let redacted = redact_secret_descriptors(&raw_input);
        assert_eq!(
            redacted["headers"]["Authorization"],
            json!("<secret:EXAMPLE_TOKEN>")
        );

        let mut scrubber = SecretScrubber::new();
        scrubber.register("EXAMPLE_TOKEN", &SecretString::from("sk_live_99887766"));
        let err = scrubber
            .scrub_result::<()>(Err(anyhow::anyhow!(
                "401 Unauthorized for header Bearer sk_live_99887766"
            )))
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains("sk_live_99887766"), "leaked secret in: {msg}");
        assert!(msg.contains("Bearer <secret:EXAMPLE_TOKEN>"), "got: {msg}");
    }

    #[test]
    fn resolves_file_secret_trimming_newlines_and_respects_optional() {
        let file_path = std::env::temp_dir().join(format!(
            "starness_secret_test_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&file_path, "super_secret_from_disk\r\n").unwrap();

        let map_val = json!({
            "X-File-Key": {
                "$starness_secret": {
                    "source": "file",
                    "name": file_path.to_string_lossy(),
                    "prefix": "Token ",
                    "optional": false
                }
            },
            "X-Optional-Missing": {
                "$starness_secret": {
                    "source": "file",
                    "name": "/nonexistent/starness/optional/secret/path",
                    "prefix": "",
                    "optional": true
                }
            }
        });

        let mut scrubber = SecretScrubber::new();
        let resolved =
            resolve_secret_string_map(map_val.as_object(), &mut scrubber).expect("resolve");
        let _ = std::fs::remove_file(&file_path);

        assert_eq!(
            resolved.get("X-File-Key").map(ExposeSecret::expose_secret),
            Some("Token super_secret_from_disk")
        );
        assert!(!resolved.contains_key("X-Optional-Missing"));
    }

    #[test]
    fn secret_availability_matches_resolve_across_env_file_and_keychain() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mock_path = std::env::temp_dir().join(format!(
            "starness_mock_kc_{}_{nanos}.json",
            std::process::id()
        ));
        let file_path = std::env::temp_dir().join(format!(
            "starness_avail_file_{}_{nanos}.txt",
            std::process::id()
        ));
        std::fs::write(&file_path, "disk_secret_123\n").unwrap();
        let prev_mock = std::env::var_os(KEYCHAIN_MOCK_FILE_ENV);
        // SAFETY: serialized by TEST_ENV_LOCK.
        unsafe {
            std::env::set_var(KEYCHAIN_MOCK_FILE_ENV, &mock_path);
        }

        let env_name = format!("STARNESS_TEST_AVAIL_ENV_{nanos}");
        // 1. Env unset and absent from keychain -> Missing.
        assert!(matches!(
            check_secret_availability(SecretSource::Env, &env_name, DEFAULT_KEYCHAIN_SERVICE, Some("m1")),
            SecretAvailability::Missing { .. }
        ));
        let mut scrubber = SecretScrubber::new();
        let env_desc = SecretDescriptor {
            source: SecretSource::Env,
            name: env_name.clone(),
            service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            prefix: String::new(),
            optional: false,
        };
        assert!(resolve_secret_descriptor(&env_desc, &mut scrubber).is_err());

        // 2. Env unset, present in scoped keychain -> Available { via: "keychain" }.
        keychain_set(
            DEFAULT_KEYCHAIN_SERVICE,
            &scoped_keychain_account(Some("m1"), &env_name),
            &SecretString::from("kc_fallback_secret"),
        )
        .unwrap();
        assert_eq!(
            check_secret_availability(SecretSource::Env, &env_name, DEFAULT_KEYCHAIN_SERVICE, Some("m1")),
            SecretAvailability::Available { via: "keychain" }
        );
        assert_eq!(
            check_secret_availability(SecretSource::Keychain, &env_name, DEFAULT_KEYCHAIN_SERVICE, Some("m1")),
            SecretAvailability::Available { via: "keychain" }
        );

        // 3. Env set -> Available { via: "env" }.
        unsafe {
            std::env::set_var(&env_name, "env_val_secret");
        }
        assert_eq!(
            check_secret_availability(SecretSource::Env, &env_name, DEFAULT_KEYCHAIN_SERVICE, Some("m1")),
            SecretAvailability::Available { via: "env" }
        );
        assert_eq!(
            resolve_secret_descriptor(&env_desc, &mut scrubber)
                .unwrap()
                .unwrap()
                .expose_secret(),
            "env_val_secret"
        );

        // 4. File present -> Available { via: "file" }.
        let file_name = file_path.to_string_lossy().into_owned();
        assert_eq!(
            check_secret_availability(SecretSource::File, &file_name, DEFAULT_KEYCHAIN_SERVICE, None),
            SecretAvailability::Available { via: "file" }
        );
        let file_desc = SecretDescriptor {
            source: SecretSource::File,
            name: file_name,
            service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            prefix: String::new(),
            optional: false,
        };
        assert_eq!(
            resolve_secret_descriptor(&file_desc, &mut scrubber)
                .unwrap()
                .unwrap()
                .expose_secret(),
            "disk_secret_123"
        );

        // 5. Keyring alias deserializes to Keychain.
        let alias_desc: SecretDescriptor = serde_json::from_value(json!({
            "source": "keyring",
            "name": &env_name
        }))
        .unwrap();
        assert_eq!(alias_desc.source, SecretSource::Keychain);

        unsafe {
            std::env::remove_var(&env_name);
            match prev_mock {
                Some(v) => std::env::set_var(KEYCHAIN_MOCK_FILE_ENV, v),
                None => std::env::remove_var(KEYCHAIN_MOCK_FILE_ENV),
            }
        }
        let _ = std::fs::remove_file(&mock_path);
        let _ = std::fs::remove_file(&file_path);
    }

    #[test]
    fn secret_source_file_missing_optional_vs_required() {
        let missing_path = std::env::temp_dir().join(format!(
            "starness_definitely_missing_secret_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let missing_name = missing_path.to_string_lossy().into_owned();
        let mut scrubber = SecretScrubber::new();

        let optional_desc = SecretDescriptor {
            source: SecretSource::File,
            name: missing_name.clone(),
            service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            prefix: String::new(),
            optional: true,
        };
        assert!(
            resolve_secret_descriptor(&optional_desc, &mut scrubber)
                .expect("missing optional file secret must return Ok(None)")
                .is_none()
        );

        let required_desc = SecretDescriptor {
            source: SecretSource::File,
            name: missing_name.clone(),
            service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            prefix: String::new(),
            optional: false,
        };
        let err = resolve_secret_descriptor(&required_desc, &mut scrubber)
            .expect_err("missing required file secret must return Err");
        assert!(
            format!("{err:#}").contains(&missing_name),
            "error should mention missing path: {err:#}"
        );
    }

    #[test]
    fn preflight_check_distinguishes_direct_vs_gateway_and_implicit_vs_explicit() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mock_path = std::env::temp_dir().join(format!(
            "starness_preflight_kc_{}_{nanos}.json",
            std::process::id()
        ));
        let prev_mock = std::env::var(KEYCHAIN_MOCK_FILE_ENV).ok();
        let prev_ts = std::env::var("TYPESAFE_API_KEY").ok();
        let prev_oai = std::env::var("OPENAI_API_KEY").ok();
        let prev_lin = std::env::var("LINEAR_API_KEY").ok();

        // SAFETY: serialized by TEST_ENV_LOCK.
        unsafe {
            std::env::set_var(KEYCHAIN_MOCK_FILE_ENV, &mock_path);
            std::env::remove_var("TYPESAFE_API_KEY");
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("LINEAR_API_KEY");
        }

        let implicit_only = vec![
            starness_starlark::SecretRequirement {
                name: "TYPESAFE_API_KEY".to_owned(),
                source: SecretSource::Env,
                service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
                optional: false,
                implicit: true,
            },
            starness_starlark::SecretRequirement {
                name: "OPENAI_API_KEY".to_owned(),
                source: SecretSource::Env,
                service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
                optional: false,
                implicit: true,
            },
        ];

        // Direct mode (gateway_configured = false): fails fast naming missing implicit keys.
        let direct_err =
            preflight_check_chart_secrets(&implicit_only, Some("triage"), false)
                .expect_err("direct mode must fail fast when implicit provider keys are missing");
        let direct_msg = format!("{direct_err:#}");
        assert!(
            direct_msg.contains("TYPESAFE_API_KEY")
                && direct_msg.contains("OPENAI_API_KEY")
                && direct_msg.contains("implicit provider key"),
            "unexpected direct-mode preflight error: {direct_msg}"
        );

        // Gateway mode (gateway_configured = true): implicit provider keys are skipped.
        preflight_check_chart_secrets(&implicit_only, Some("triage"), true)
            .expect("gateway mode must allow missing implicit provider keys");

        // Gateway mode with an explicit required secret still fails fast.
        let mut with_explicit = implicit_only.clone();
        with_explicit.push(starness_starlark::SecretRequirement {
            name: "LINEAR_API_KEY".to_owned(),
            source: SecretSource::Env,
            service: DEFAULT_KEYCHAIN_SERVICE.to_owned(),
            optional: false,
            implicit: false,
        });
        let gw_err = preflight_check_chart_secrets(&with_explicit, Some("triage"), true)
            .expect_err("gateway mode must still fail fast on missing explicit secret");
        let gw_msg = format!("{gw_err:#}");
        assert!(
            gw_msg.contains("LINEAR_API_KEY")
                && gw_msg.contains("explicit secret")
                && !gw_msg.contains("TYPESAFE_API_KEY"),
            "unexpected gateway-mode preflight error: {gw_msg}"
        );

        // Restore env.
        unsafe {
            match prev_mock {
                Some(v) => std::env::set_var(KEYCHAIN_MOCK_FILE_ENV, v),
                None => std::env::remove_var(KEYCHAIN_MOCK_FILE_ENV),
            }
            match prev_ts {
                Some(v) => std::env::set_var("TYPESAFE_API_KEY", v),
                None => std::env::remove_var("TYPESAFE_API_KEY"),
            }
            match prev_oai {
                Some(v) => std::env::set_var("OPENAI_API_KEY", v),
                None => std::env::remove_var("OPENAI_API_KEY"),
            }
            match prev_lin {
                Some(v) => std::env::set_var("LINEAR_API_KEY", v),
                None => std::env::remove_var("LINEAR_API_KEY"),
            }
        }
        let _ = std::fs::remove_file(&mock_path);
    }
}
