//! Model pricing catalog (`models.dev`) with vendored offline fallback, daily background cache,
//! user overrides, and cost resolution waterfall.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use starness_ir::{BillingMode, CostSource, ModelPricing, TokenUsage, UsageCost};

/// Upstream catalog URL fetched by `starness pricing update` and daily background refresh.
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";

/// Default cache TTL (24 hours).
pub const DEFAULT_CACHE_TTL_SECS: u64 = 86_400;

/// Set to `1` / `true` to disable automatic background pricing fetches.
pub const PRICING_OFFLINE_ENV: &str = "STARNESS_PRICING_OFFLINE";

/// Override daily cache TTL in seconds.
pub const PRICING_TTL_ENV: &str = "STARNESS_PRICING_TTL_SECS";

/// Override path to user custom pricing JSON file.
pub const PRICING_OVERRIDES_ENV: &str = "STARNESS_PRICING_OVERRIDES";

/// Override cache directory path (defaults to OS cache dir + `/starness`).
pub const CACHE_DIR_ENV: &str = "STARNESS_CACHE_DIR";

/// Vendored compact snapshot of `models.dev/api.json` refreshed by `scripts/fetch-models-pricing.sh`.
const VENDORED_PRICING_JSON: &str = include_str!("../data/models.dev.json");

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CompactModelEntry {
    pub input: f64,
    pub output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

impl From<&CompactModelEntry> for ModelPricing {
    fn from(e: &CompactModelEntry) -> Self {
        Self {
            input_per_million: e.input,
            output_per_million: e.output,
            cache_read_per_million: e.cache_read,
            cache_write_per_million: e.cache_write,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CompactCatalogFile {
    pub generated_at_unix: u64,
    pub providers: HashMap<String, HashMap<String, CompactModelEntry>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct CacheMeta {
    fetched_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
}

/// Diagnostic summary returned by `starness pricing status` and `starness pricing update`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PricingStatus {
    pub source: String,
    pub generated_at_unix: u64,
    pub cache_path: PathBuf,
    pub cache_exists: bool,
    pub cache_age_secs: Option<u64>,
    pub overrides_path: PathBuf,
    pub overrides_count: usize,
    pub provider_count: usize,
    pub model_count: usize,
}

/// Driver family used for `BillingMode::Auto` inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverFamily {
    Llm,
    Decide,
    Acp,
}

/// Result of resolving billing mode and cost for a single call.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedCost {
    pub effective_billing: BillingMode,
    pub metered_cost_usd: Option<f64>,
    pub equivalent_cost_usd: Option<f64>,
    pub breakdown: Option<UsageCost>,
    pub source: CostSource,
}

#[derive(Debug, Clone)]
struct LoadedCatalog {
    source: &'static str,
    generated_at_unix: u64,
    /// Lowercased `provider -> model_id -> ModelPricing`.
    providers: HashMap<String, HashMap<String, ModelPricing>>,
}

impl LoadedCatalog {
    fn from_compact(file: CompactCatalogFile, source: &'static str) -> Self {
        let mut providers = HashMap::with_capacity(file.providers.len());
        for (prov, models) in file.providers {
            let mut inner = HashMap::with_capacity(models.len());
            for (model_id, entry) in models {
                inner.insert(model_id.to_ascii_lowercase(), ModelPricing::from(&entry));
            }
            providers.insert(prov.to_ascii_lowercase(), inner);
        }
        Self {
            source,
            generated_at_unix: file.generated_at_unix,
            providers,
        }
    }

    fn model_count(&self) -> usize {
        self.providers.values().map(HashMap::len).sum()
    }

    fn lookup(&self, provider: &str, model: &str) -> Option<ModelPricing> {
        let raw_model = model.trim().to_ascii_lowercase();
        if raw_model.is_empty() {
            return None;
        }
        let norm_prov = normalize_provider(provider);

        // 1. Direct provider match (exact, then suffix-stripped, then slash-stripped).
        if !norm_prov.is_empty()
            && let Some(models) = self.providers.get(norm_prov)
            && let Some(p) = lookup_in_provider(models, &raw_model)
        {
            return Some(p);
        }

        // 2. If model itself has a `provider/model` prefix (e.g. OpenRouter or genai namespace).
        if let Some((prefix, rest)) = raw_model.split_once('/') {
            let prefix_prov = normalize_provider(prefix);
            if let Some(models) = self.providers.get(prefix_prov)
                && let Some(p) = lookup_in_provider(models, rest)
            {
                return Some(p);
            }
        }

        // 3. Fallback across primary lab providers when provider is unknown/generic (e.g. ACP CLI).
        for fallback_prov in ["anthropic", "openai", "google", "deepseek", "xai", "openrouter"] {
            if let Some(models) = self.providers.get(fallback_prov)
                && let Some(p) = lookup_in_provider(models, &raw_model)
            {
                return Some(p);
            }
        }
        None
    }
}

fn lookup_in_provider(
    models: &HashMap<String, ModelPricing>,
    raw_model: &str,
) -> Option<ModelPricing> {
    if let Some(&p) = models.get(raw_model) {
        return Some(p);
    }
    // Try stripping a `provider/` prefix if present (when querying the lab provider directly).
    if let Some((_, rest)) = raw_model.split_once('/')
        && let Some(&p) = models.get(rest)
    {
        return Some(p);
    }
    // Try stripping trailing date suffix like `-20250929`, `-2024-08-06`, or `@20250929`.
    if let Some(stripped) = strip_date_suffix(raw_model)
        && let Some(&p) = models.get(stripped)
    {
        return Some(p);
    }
    None
}

fn strip_date_suffix(model: &str) -> Option<&str> {
    if let Some((base, _)) = model.rsplit_once('@') {
        return Some(base);
    }
    // `-YYYYMMDD` (8 digits)
    if model.len() > 9 {
        let split_at = model.len() - 9;
        if model.as_bytes()[split_at] == b'-'
            && model[split_at + 1..].bytes().all(|b| b.is_ascii_digit())
        {
            return Some(&model[..split_at]);
        }
    }
    // `-YYYY-MM-DD` (10 chars)
    if model.len() > 11 {
        let split_at = model.len() - 11;
        let tail = &model[split_at..];
        let b = tail.as_bytes();
        if b[0] == b'-'
            && b[5] == b'-'
            && b[8] == b'-'
            && b[1..5].iter().all(u8::is_ascii_digit)
            && b[6..8].iter().all(u8::is_ascii_digit)
            && b[9..11].iter().all(u8::is_ascii_digit)
        {
            return Some(&model[..split_at]);
        }
    }
    None
}

/// Maps Starness / `genai` / `decision-rs` provider names to `models.dev` provider keys.
pub fn normalize_provider(provider: &str) -> &str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => "anthropic",
        "openai" => "openai",
        "gemini" | "google" => "google",
        "openrouter" => "openrouter",
        "fireworks" | "fireworks-ai" | "fireworks_ai" => "fireworks-ai",
        "together" | "togetherai" | "together-ai" => "togetherai",
        "groq" => "groq",
        "xai" | "x-ai" => "xai",
        "deepseek" => "deepseek",
        "cohere" => "cohere",
        "bedrock" | "amazon-bedrock" => "amazon-bedrock",
        "vertex" | "google-vertex" => "google-vertex",
        "cloudflare" | "cloudflare-workers-ai" => "cloudflare-workers-ai",
        "mistral" => "mistral",
        "ollama" => "ollama",
        _ => provider.trim(),
    }
}

/// Parses raw `https://models.dev/api.json` into our compact catalog representation.
pub fn parse_raw_models_dev(raw: &str, now_unix: u64) -> anyhow::Result<CompactCatalogFile> {
    let root: HashMap<String, Value> =
        serde_json::from_str(raw).context("failed parsing models.dev/api.json")?;
    let mut providers = HashMap::new();
    for (prov_id, prov_val) in root {
        let Some(models_obj) = prov_val.get("models").and_then(Value::as_object) else {
            continue;
        };
        let mut prov_models = HashMap::new();
        for (model_id, model_val) in models_obj {
            let Some(cost_obj) = model_val.get("cost").and_then(Value::as_object) else {
                continue;
            };
            let input_opt = cost_obj.get("input").and_then(Value::as_f64);
            let output_opt = cost_obj.get("output").and_then(Value::as_f64);
            if input_opt.is_none() && output_opt.is_none() {
                continue;
            }
            let entry = CompactModelEntry {
                input: input_opt.unwrap_or(0.0),
                output: output_opt.unwrap_or(0.0),
                cache_read: cost_obj.get("cache_read").and_then(Value::as_f64),
                cache_write: cost_obj.get("cache_write").and_then(Value::as_f64),
            };
            prov_models.insert(model_id.clone(), entry);
        }
        if !prov_models.is_empty() {
            providers.insert(prov_id, prov_models);
        }
    }
    Ok(CompactCatalogFile {
        generated_at_unix: now_unix,
        providers,
    })
}

/// Global pricing catalog service backed by vendored snapshot, daily cache, and user overrides.
pub struct PricingService {
    catalog: RwLock<LoadedCatalog>,
    overrides: HashMap<String, ModelPricing>,
    cache_path: PathBuf,
    meta_path: PathBuf,
    overrides_path: PathBuf,
    refresh_triggered: AtomicBool,
}

impl PricingService {
    /// Returns the process-wide [`PricingService`] singleton.
    pub fn global() -> &'static Self {
        static INSTANCE: OnceLock<PricingService> = OnceLock::new();
        INSTANCE.get_or_init(Self::load_default)
    }

    fn load_default() -> Self {
        let cache_dir = default_cache_dir();
        let cache_path = cache_dir.join("models.dev.json");
        let meta_path = cache_dir.join("models.dev.meta.json");
        let overrides_path = default_overrides_path();

        let vendored = serde_json::from_str::<CompactCatalogFile>(VENDORED_PRICING_JSON)
            .map(|c| LoadedCatalog::from_compact(c, "vendored"))
            .unwrap_or_else(|_| LoadedCatalog {
                source: "empty",
                generated_at_unix: 0,
                providers: HashMap::new(),
            });

        let active = load_cached_catalog(&cache_path)
            .filter(|c| c.generated_at_unix >= vendored.generated_at_unix)
            .unwrap_or(vendored);

        let overrides = load_user_overrides(&overrides_path);

        Self {
            catalog: RwLock::new(active),
            overrides,
            cache_path,
            meta_path,
            overrides_path,
            refresh_triggered: AtomicBool::new(false),
        }
    }

    /// Returns diagnostic status of the active pricing catalog and local cache.
    pub fn status(&self) -> PricingStatus {
        let guard = self
            .catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cache_exists = self.cache_path.is_file();
        let cache_age_secs = read_cache_meta(&self.meta_path).map(|m| {
            now_unix_secs().saturating_sub(m.fetched_at_unix)
        });
        PricingStatus {
            source: guard.source.to_owned(),
            generated_at_unix: guard.generated_at_unix,
            cache_path: self.cache_path.clone(),
            cache_exists,
            cache_age_secs,
            overrides_path: self.overrides_path.clone(),
            overrides_count: self.overrides.len(),
            provider_count: guard.providers.len(),
            model_count: guard.model_count(),
        }
    }

    /// Looks up per-million-token pricing for `(provider, model)` checking user overrides first,
    /// then the active `models.dev` catalog.
    pub fn lookup(&self, provider: &str, model: &str) -> Option<(ModelPricing, CostSource)> {
        self.maybe_spawn_background_refresh();

        if let Some(p) = self.lookup_user_override(provider, model) {
            return Some((p, CostSource::UserOverride));
        }
        let guard = self
            .catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .lookup(provider, model)
            .map(|p| (p, CostSource::Catalog))
    }

    fn lookup_user_override(&self, provider: &str, model: &str) -> Option<ModelPricing> {
        if self.overrides.is_empty() {
            return None;
        }
        let norm_prov = normalize_provider(provider);
        let m_low = model.trim().to_ascii_lowercase();
        let scoped_key = format!("{norm_prov}:{m_low}");
        self.overrides
            .get(&scoped_key)
            .or_else(|| self.overrides.get(&format!("{norm_prov}/{m_low}")))
            .or_else(|| self.overrides.get(&m_low))
            .copied()
    }

    /// Resolves effective billing mode and USD cost using the full pricing waterfall.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_cost(
        &self,
        family: DriverFamily,
        provider: &str,
        model: &str,
        endpoint: Option<&str>,
        has_explicit_api_key_env: bool,
        billing: BillingMode,
        model_override: Option<ModelPricing>,
        reported_cost_usd: Option<f64>,
        usage: &TokenUsage,
    ) -> ResolvedCost {
        let effective_billing = resolve_effective_billing(
            family,
            provider,
            endpoint,
            has_explicit_api_key_env,
            billing,
        );

        if effective_billing == BillingMode::Local {
            return ResolvedCost {
                effective_billing,
                metered_cost_usd: Some(0.0),
                equivalent_cost_usd: None,
                breakdown: Some(UsageCost::default()),
                source: CostSource::LocalZero,
            };
        }

        // Determine base cost (provider-reported -> model override -> user override -> catalog).
        let (breakdown, source) = if let Some(reported) = reported_cost_usd
            && reported.is_finite()
            && reported >= 0.0
        {
            (Some(UsageCost::from_total(reported)), CostSource::ProviderReported)
        } else if let Some(pricing) = model_override {
            (Some(pricing.estimate_cost(usage)), CostSource::ModelOverride)
        } else if let Some((pricing, src)) = self.lookup(provider, model) {
            (Some(pricing.estimate_cost(usage)), src)
        } else {
            (None, CostSource::Unpriced)
        };

        let total = breakdown.map(|b| b.total_usd);
        match effective_billing {
            BillingMode::Api => ResolvedCost {
                effective_billing,
                metered_cost_usd: total,
                equivalent_cost_usd: None,
                breakdown,
                source,
            },
            BillingMode::Subscription => ResolvedCost {
                effective_billing,
                metered_cost_usd: Some(0.0),
                equivalent_cost_usd: total,
                breakdown,
                source,
            },
            BillingMode::Local | BillingMode::Auto => unreachable!(),
        }
    }

    /// Spawns a non-blocking background refresh if the local cache is missing or older than TTL.
    pub fn maybe_spawn_background_refresh(&self) {
        if cfg!(test) || is_offline_env_set() {
            return;
        }
        if self.refresh_triggered.swap(true, Ordering::AcqRel) {
            return;
        }
        let ttl = configured_ttl_secs();
        let is_fresh = read_cache_meta(&self.meta_path)
            .map(|m| now_unix_secs().saturating_sub(m.fetched_at_unix) < ttl)
            .unwrap_or(false);
        if is_fresh {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async {
                let _ = PricingService::global().refresh_inner(Duration::from_secs(5)).await;
            });
        }
    }

    /// Synchronously fetches `https://models.dev/api.json`, updates the on-disk cache,
    /// and hot-swaps the in-memory catalog. Used by `starness pricing update`.
    pub async fn refresh_now(&self) -> anyhow::Result<PricingStatus> {
        self.refresh_inner(Duration::from_secs(20)).await?;
        Ok(self.status())
    }

    async fn refresh_inner(&self, timeout: Duration) -> anyhow::Result<()> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(concat!("starness/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("failed building HTTP client for pricing refresh")?;

        let prev_meta = read_cache_meta(&self.meta_path);
        let mut req = client.get(MODELS_DEV_URL);
        if let Some(etag) = prev_meta.as_ref().and_then(|m| m.etag.as_deref()) {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }

        let resp = req
            .send()
            .await
            .with_context(|| format!("failed fetching {MODELS_DEV_URL}"))?;

        let now = now_unix_secs();
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            let meta = CacheMeta {
                fetched_at_unix: now,
                etag: prev_meta.and_then(|m| m.etag),
            };
            let _ = write_cache_meta(&self.meta_path, &meta);
            return Ok(());
        }

        if !resp.status().is_success() {
            anyhow::bail!("models.dev returned HTTP {}", resp.status());
        }

        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = resp
            .text()
            .await
            .context("failed reading models.dev response body")?;
        let compact = parse_raw_models_dev(&body, now)?;

        write_atomic_json(&self.cache_path, &compact)?;
        write_cache_meta(
            &self.meta_path,
            &CacheMeta {
                fetched_at_unix: now,
                etag,
            },
        )?;

        let loaded = LoadedCatalog::from_compact(compact, "cached");
        let mut guard = self
            .catalog
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = loaded;
        Ok(())
    }
}

/// Resolves [`BillingMode::Auto`] into a concrete billing mode (`Api`, `Subscription`, or `Local`).
pub fn resolve_effective_billing(
    family: DriverFamily,
    provider: &str,
    endpoint: Option<&str>,
    has_explicit_api_key_env: bool,
    requested: BillingMode,
) -> BillingMode {
    if requested != BillingMode::Auto {
        return requested;
    }
    if provider.eq_ignore_ascii_case("ollama") || endpoint.is_some_and(is_local_endpoint) {
        return BillingMode::Local;
    }
    match family {
        DriverFamily::Llm | DriverFamily::Decide => BillingMode::Api,
        DriverFamily::Acp => {
            if has_explicit_api_key_env {
                BillingMode::Api
            } else {
                BillingMode::Subscription
            }
        }
    }
}

fn is_local_endpoint(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("://localhost")
        || lower.contains("://127.0.0.1")
        || lower.contains("://[::1]")
        || lower.contains("://0.0.0.0")
}

/// Parses an optional `ModelPricing` JSON object from a Starlark model/agent spec.
pub fn parse_model_pricing_value(val: Option<&Value>) -> Option<ModelPricing> {
    let obj = val?.as_object()?;
    let input = obj
        .get("input_per_million")
        .or_else(|| obj.get("input"))
        .and_then(Value::as_f64)?;
    let output = obj
        .get("output_per_million")
        .or_else(|| obj.get("output"))
        .and_then(Value::as_f64)?;
    let cache_read = obj
        .get("cache_read_per_million")
        .or_else(|| obj.get("cache_read"))
        .and_then(Value::as_f64);
    let cache_write = obj
        .get("cache_write_per_million")
        .or_else(|| obj.get("cache_write"))
        .and_then(Value::as_f64);
    Some(ModelPricing {
        input_per_million: input,
        output_per_million: output,
        cache_read_per_million: cache_read,
        cache_write_per_million: cache_write,
    })
}

/// Parses an optional `billing` string field from a Starlark model/agent spec.
pub fn parse_billing_mode_value(val: Option<&Value>) -> BillingMode {
    val.and_then(Value::as_str)
        .and_then(BillingMode::parse_str)
        .unwrap_or(BillingMode::Auto)
}

fn is_offline_env_set() -> bool {
    std::env::var(PRICING_OFFLINE_ENV)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn configured_ttl_secs() -> u64 {
    std::env::var(PRICING_TTL_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CACHE_TTL_SECS)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_cache_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(CACHE_DIR_ENV)
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("starness");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        #[cfg(target_os = "macos")]
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("starness");
        }
        #[cfg(not(target_os = "macos"))]
        {
            return PathBuf::from(home).join(".cache").join("starness");
        }
    }
    std::env::temp_dir().join("starness-cache")
}

fn default_overrides_path() -> PathBuf {
    if let Ok(p) = std::env::var(PRICING_OVERRIDES_ENV)
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("starness").join("pricing.json");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".config")
            .join("starness")
            .join("pricing.json");
    }
    PathBuf::from("pricing.json")
}

fn load_cached_catalog(path: &Path) -> Option<LoadedCatalog> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: CompactCatalogFile = serde_json::from_str(&raw).ok()?;
    Some(LoadedCatalog::from_compact(parsed, "cached"))
}

fn read_cache_meta(path: &Path) -> Option<CacheMeta> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache_meta(path: &Path, meta: &CacheMeta) -> anyhow::Result<()> {
    write_atomic_json(path, meta)
}

fn write_atomic_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed creating directory {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec(value).context("failed serializing JSON")?;
    std::fs::write(&tmp, bytes)
        .with_context(|| format!("failed writing temp file {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("failed moving {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

fn load_user_overrides(path: &Path) -> HashMap<String, ModelPricing> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(map) = serde_json::from_str::<HashMap<String, Value>>(&raw) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (k, v) in map {
        if let Some(p) = parse_model_pricing_value(Some(&v)) {
            out.insert(k.trim().to_ascii_lowercase(), p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendored_catalog_loads_and_resolves_major_models() {
        let svc = PricingService::global();
        let status = svc.status();
        assert!(status.provider_count > 5, "expected vendored providers");
        assert!(status.model_count > 50, "expected vendored models");
        assert!(svc.lookup("anthropic", "claude-sonnet-4-5").is_some()
            || svc.lookup("anthropic", "claude-3-5-sonnet-20241022").is_some()
            || svc.lookup("openai", "gpt-4o").is_some());
    }

    #[test]
    fn billing_mode_waterfall_handles_subscription_local_and_overrides() {
        let svc = PricingService::global();
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cache_read_tokens: Some(200_000),
            cache_write_tokens: None,
            reasoning_tokens: None,
            total_tokens: 1_100_000,
        };
        let custom = ModelPricing {
            input_per_million: 2.0,
            output_per_million: 10.0,
            cache_read_per_million: Some(0.5),
            cache_write_per_million: None,
        };

        // API + model override
        let api_res = svc.resolve_cost(
            DriverFamily::Llm,
            "custom-host",
            "my-model",
            None,
            false,
            BillingMode::Auto,
            Some(custom),
            None,
            &usage,
        );
        assert_eq!(api_res.effective_billing, BillingMode::Api);
        assert_eq!(api_res.source, CostSource::ModelOverride);
        // 800k * 2.0/M + 200k * 0.5/M + 100k * 10.0/M = 1.6 + 0.1 + 1.0 = 2.7
        assert!((api_res.metered_cost_usd.unwrap() - 2.7).abs() < 1e-9);

        // ACP default (no API key) -> Subscription (metered = 0, equivalent = reported)
        let sub_res = svc.resolve_cost(
            DriverFamily::Acp,
            "anthropic",
            "claude-sonnet-4-5",
            None,
            false,
            BillingMode::Auto,
            None,
            Some(0.42),
            &usage,
        );
        assert_eq!(sub_res.effective_billing, BillingMode::Subscription);
        assert_eq!(sub_res.metered_cost_usd, Some(0.0));
        assert_eq!(sub_res.equivalent_cost_usd, Some(0.42));
        assert_eq!(sub_res.source, CostSource::ProviderReported);

        // Localhost endpoint -> Local ($0, never unpriced)
        let local_res = svc.resolve_cost(
            DriverFamily::Llm,
            "openai",
            "my-local-llama",
            Some("http://localhost:11434/v1"),
            false,
            BillingMode::Auto,
            None,
            None,
            &usage,
        );
        assert_eq!(local_res.effective_billing, BillingMode::Local);
        assert_eq!(local_res.metered_cost_usd, Some(0.0));
        assert_eq!(local_res.source, CostSource::LocalZero);
    }

    #[test]
    fn strip_date_suffix_handles_compact_and_hyphenated_dates() {
        assert_eq!(
            strip_date_suffix("claude-sonnet-4-5-20250929"),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(strip_date_suffix("gpt-4o-2024-08-06"), Some("gpt-4o"));
        assert_eq!(
            strip_date_suffix("claude-3-5-sonnet@20241022"),
            Some("claude-3-5-sonnet")
        );
        assert_eq!(strip_date_suffix("gpt-4o"), None);
    }
}
