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

/// Upstream catalog URL fetched by `starness pricing update` / `starness models list --refresh`
/// and daily background refresh. Includes specialized model types (`decision`, `embedding`, etc.).
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json?type=all";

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
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub model_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u64>,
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

/// Result of validating a hosted `@starness/decide` `(provider, model)` pair against the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionModelCheck {
    /// Confirmed supported hosted decision model (from `models.dev` `type == "decision"` or built-in `decision-rs` alias).
    Supported,
    /// Known in `models.dev` (or another provider's decision set) as incompatible with this hosted decision provider.
    KnownNonDecision {
        detected_type: String,
        supported_examples: Vec<String>,
    },
    /// Not present in `models.dev` yet (e.g. a brand-new model before daily cache refresh).
    Unknown { supported_examples: Vec<String> },
}

/// Result of validating a hosted `@starness/llm` model against the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmModelCheck {
    /// Confirmed chat/LLM model in `models.dev`.
    Supported { deprecated: bool },
    /// Known non-chat model (e.g. `decision`, `embedding`, `speech`, `transcription`, `image`, `video`, `reranking`).
    KnownNonChat { detected_type: String },
    /// Not present in `models.dev` (e.g. local/Ollama, fine-tune, or brand-new model).
    Unknown,
}

/// Filter options for `starness models list` / [`PricingService::list_models`].
#[derive(Debug, Clone, Default)]
pub struct ModelListFilter {
    /// Explicit provider keys to include (normalized). When empty and `!all_providers`, defaults to
    /// Starness-routable primary providers.
    pub providers: Vec<String>,
    /// Include all 300+ `models.dev` providers instead of only Starness-routable primary providers.
    pub all_providers: bool,
    /// Filter by model type: `"chat"`, `"decision"`, `"all"`, or a specific `models.dev` type.
    /// Defaults to `"chat"` (or `"decision"` when `"decision"` is in `capabilities`).
    pub model_type: Option<String>,
    /// Required capabilities (`structured_output`, `tool_call`, `reasoning`, `vision`, `pdf`, `decision`).
    pub capabilities: Vec<String>,
    /// Case-insensitive substring filter against `provider/model` or `model`.
    pub search: Option<String>,
    /// Include models marked `status == "deprecated"`.
    pub include_deprecated: bool,
    /// Include dated snapshot aliases (`-YYYYMMDD`, `-YYYY-MM-DD`, `@YYYYMMDD`).
    pub include_dated_aliases: bool,
    /// Maximum number of rows to return (`0` = unlimited).
    pub limit: usize,
}

/// One model row returned by [`PricingService::list_models`] and [`PricingService::lookup_model`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCatalogRow {
    pub provider: String,
    pub model: String,
    pub model_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub pricing: ModelPricing,
    pub tool_call: bool,
    pub structured_output: bool,
    pub reasoning: bool,
    pub input_modalities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u64>,
    /// True if the model can also be called via `@starness/decide` on this provider.
    pub supports_decisions: bool,
}

/// Primary providers natively routable by `@starness/llm` (`genai`) and `@starness/decide` (`decision-rs`).
pub const PRIMARY_STARNESS_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "google",
    "deepseek",
    "xai",
    "openrouter",
    "cloudflare-workers-ai",
    "typesafe",
];

#[derive(Debug, Clone)]
struct CatalogEntry {
    id: String,
    pricing: ModelPricing,
    model_type: Option<String>,
    release_date: Option<String>,
    status: Option<String>,
    tool_call: bool,
    structured_output: bool,
    reasoning: bool,
    input_modalities: Vec<String>,
    context_limit: Option<u64>,
    output_limit: Option<u64>,
}

impl CatalogEntry {
    fn from_compact(id: String, e: &CompactModelEntry) -> Self {
        Self {
            id,
            pricing: ModelPricing::from(e),
            model_type: e.model_type.clone(),
            release_date: e.release_date.clone(),
            status: e.status.clone(),
            tool_call: e.tool_call.unwrap_or(false),
            structured_output: e.structured_output.unwrap_or(false),
            reasoning: e.reasoning.unwrap_or(false),
            input_modalities: e
                .input_modalities
                .clone()
                .unwrap_or_else(|| vec!["text".to_owned()]),
            context_limit: e.context_limit,
            output_limit: e.output_limit,
        }
    }

    fn effective_type(&self) -> &str {
        self.model_type.as_deref().unwrap_or("chat")
    }

    fn is_decision(&self) -> bool {
        self.effective_type().eq_ignore_ascii_case("decision")
    }

    fn is_chat(&self) -> bool {
        self.effective_type().eq_ignore_ascii_case("chat")
    }

    fn is_deprecated(&self) -> bool {
        self.status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("deprecated"))
    }

    fn to_row(&self, provider: &str, supports_decisions: bool) -> ModelCatalogRow {
        ModelCatalogRow {
            provider: provider.to_owned(),
            model: self.id.clone(),
            model_type: self.effective_type().to_owned(),
            release_date: self.release_date.clone(),
            status: self.status.clone(),
            pricing: self.pricing,
            tool_call: self.tool_call,
            structured_output: self.structured_output,
            reasoning: self.reasoning,
            input_modalities: self.input_modalities.clone(),
            context_limit: self.context_limit,
            output_limit: self.output_limit,
            supports_decisions,
        }
    }
}

/// Built-in hosted decision models supported natively by `decision-rs` per normalized provider.
/// Supplements `models.dev` for dual-mode models (`openai/gpt-6-luna`) and direct-endpoint
/// providers not indexed under their own key in `models.dev` (`typesafe`, `google/gemini-decision-1`).
pub fn builtin_decision_models(provider: &str) -> &'static [&'static str] {
    match normalize_provider(provider) {
        "openai" => &["gpt-6-luna"],
        "google" => &["gemini-decision-1"],
        "typesafe" | "jev" => &["jev-1.14.0", "jev-1.13.0", "jev-latest", "jev-1.14", "jev-1.13"],
        "openrouter" => &["typesafe/jev-1.14", "typesafe/jev-1.13", "~typesafe/jev-latest"],
        "cloudflare-workers-ai" => &[
            "clef",
            "clef-flash",
            "clef-omni",
            "@cf/cloudflare/clef",
            "@cf/cloudflare/clef-flash",
            "@cf/cloudflare/clef-omni",
        ],
        _ => &[],
    }
}

fn is_builtin_decision_model(provider: &str, model_lower: &str) -> bool {
    builtin_decision_models(provider).contains(&model_lower)
}

/// Pure decision-only built-in models that cannot be invoked as `@starness/llm` chat models.
fn is_pure_builtin_decision_model(model_lower: &str) -> bool {
    matches!(
        model_lower,
        "gemini-decision-1"
            | "google/gemini-decision-1"
            | "jev-1.13"
            | "jev-1.13.0"
            | "jev-1.14"
            | "jev-1.14.0"
            | "jev-latest"
            | "typesafe/jev-1.13"
            | "typesafe/jev-1.14"
            | "~typesafe/jev-latest"
            | "clef"
            | "clef-flash"
            | "clef-omni"
            | "@cf/cloudflare/clef"
            | "@cf/cloudflare/clef-flash"
            | "@cf/cloudflare/clef-omni"
            | "openai/gpt-6-luna-decisions"
    )
}

/// Synthetic built-in hosted decision entries surfaced in `starness models list --type decision`
/// when `models.dev` doesn't index them directly under that provider with `type == "decision"`.
fn synthetic_builtin_decision_rows(catalog: &LoadedCatalog) -> Vec<ModelCatalogRow> {
    let mut rows = Vec::new();

    // OpenAI dual-mode `gpt-6-luna`: pull pricing/metadata from `openai/gpt-6-luna` if present.
    let luna_entry = catalog
        .providers
        .get("openai")
        .and_then(|m| m.get("gpt-6-luna"));
    rows.push(ModelCatalogRow {
        provider: "openai".to_owned(),
        model: "gpt-6-luna".to_owned(),
        model_type: "decision".to_owned(),
        release_date: luna_entry.and_then(|e| e.release_date.clone()),
        status: luna_entry.and_then(|e| e.status.clone()),
        pricing: luna_entry.map(|e| e.pricing).unwrap_or(ModelPricing {
            input_per_million: 0.1,
            output_per_million: 0.5,
            cache_read_per_million: Some(0.01),
            cache_write_per_million: Some(0.125),
        }),
        tool_call: false,
        structured_output: true,
        reasoning: false,
        input_modalities: luna_entry
            .map(|e| e.input_modalities.clone())
            .unwrap_or_else(|| vec!["text".to_owned(), "image".to_owned()]),
        context_limit: luna_entry.and_then(|e| e.context_limit),
        output_limit: luna_entry.and_then(|e| e.output_limit),
        supports_decisions: true,
    });

    // Google direct `gemini-decision-1`: borrow pricing/metadata from `openrouter/google/gemini-decision-1` if present.
    let gemini_entry = catalog
        .providers
        .get("openrouter")
        .and_then(|m| m.get("google/gemini-decision-1"));
    rows.push(ModelCatalogRow {
        provider: "google".to_owned(),
        model: "gemini-decision-1".to_owned(),
        model_type: "decision".to_owned(),
        release_date: gemini_entry.and_then(|e| e.release_date.clone()),
        status: gemini_entry.and_then(|e| e.status.clone()),
        pricing: gemini_entry.map(|e| e.pricing).unwrap_or(ModelPricing {
            input_per_million: 0.1,
            output_per_million: 0.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
        }),
        tool_call: false,
        structured_output: true,
        reasoning: false,
        input_modalities: vec!["text".to_owned(), "image".to_owned()],
        context_limit: gemini_entry.and_then(|e| e.context_limit),
        output_limit: gemini_entry.and_then(|e| e.output_limit),
        supports_decisions: true,
    });

    // TypeSafe direct `jev-1.14.0` and `jev-latest`: borrow pricing/metadata from `openrouter/typesafe/jev-1.14`.
    let jev_entry = catalog
        .providers
        .get("openrouter")
        .and_then(|m| m.get("typesafe/jev-1.14"));
    for model_id in ["jev-1.14.0", "jev-latest"] {
        rows.push(ModelCatalogRow {
            provider: "typesafe".to_owned(),
            model: model_id.to_owned(),
            model_type: "decision".to_owned(),
            release_date: jev_entry.and_then(|e| e.release_date.clone()),
            status: jev_entry.and_then(|e| e.status.clone()),
            pricing: jev_entry.map(|e| e.pricing).unwrap_or(ModelPricing {
                input_per_million: 0.042,
                output_per_million: 0.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            }),
            tool_call: false,
            structured_output: true,
            reasoning: false,
            input_modalities: vec!["text".to_owned()],
            context_limit: jev_entry.and_then(|e| e.context_limit),
            output_limit: jev_entry.and_then(|e| e.output_limit),
            supports_decisions: true,
        });
    }

    rows
}

#[derive(Debug, Clone)]
struct LoadedCatalog {
    source: &'static str,
    generated_at_unix: u64,
    /// Lowercased `provider -> model_id_lower -> CatalogEntry`.
    providers: HashMap<String, HashMap<String, CatalogEntry>>,
}

impl LoadedCatalog {
    fn from_compact(file: CompactCatalogFile, source: &'static str) -> Self {
        let mut providers = HashMap::with_capacity(file.providers.len());
        for (prov, models) in file.providers {
            let mut inner = HashMap::with_capacity(models.len());
            for (model_id, entry) in models {
                let key = model_id.to_ascii_lowercase();
                inner.insert(key, CatalogEntry::from_compact(model_id, &entry));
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

    fn lookup_entry(&self, provider: &str, model: &str) -> Option<&CatalogEntry> {
        let raw_model = model.trim().to_ascii_lowercase();
        if raw_model.is_empty() {
            return None;
        }
        let norm_prov = normalize_provider(provider);

        // 1. Direct provider match (exact, then slash-stripped, then date-stripped).
        if !norm_prov.is_empty()
            && let Some(models) = self.providers.get(norm_prov)
            && let Some(e) = lookup_in_provider(models, &raw_model)
        {
            return Some(e);
        }

        // 2. If model itself has a `provider/model` prefix (e.g. OpenRouter or genai namespace).
        if let Some((prefix, rest)) = raw_model.split_once('/') {
            let prefix_prov = normalize_provider(prefix);
            if let Some(models) = self.providers.get(prefix_prov)
                && let Some(e) = lookup_in_provider(models, rest)
            {
                return Some(e);
            }
        }

        // 3. Fallback across primary lab providers when provider is unknown/generic (e.g. ACP CLI).
        for fallback_prov in [
            "anthropic",
            "openai",
            "google",
            "deepseek",
            "xai",
            "openrouter",
            "cloudflare-workers-ai",
        ] {
            if let Some(models) = self.providers.get(fallback_prov)
                && let Some(e) = lookup_in_provider(models, &raw_model)
            {
                return Some(e);
            }
        }
        None
    }

    fn lookup(&self, provider: &str, model: &str) -> Option<ModelPricing> {
        self.lookup_entry(provider, model).map(|e| e.pricing)
    }

    fn supported_decision_examples(&self, provider: &str) -> Vec<String> {
        let norm_prov = normalize_provider(provider);
        let mut out: Vec<String> = Vec::new();
        for &m in builtin_decision_models(norm_prov) {
            if !out.iter().any(|x| x == m) {
                out.push(m.to_owned());
            }
        }
        if let Some(models) = self.providers.get(norm_prov) {
            let mut extra: Vec<&str> = models
                .values()
                .filter(|e| e.is_decision() && !e.is_deprecated())
                .map(|e| e.id.as_str())
                .collect();
            extra.sort_unstable();
            for m in extra {
                if out.len() >= 8 {
                    break;
                }
                if !out.iter().any(|x| x.eq_ignore_ascii_case(m)) {
                    out.push(m.to_owned());
                }
            }
        }
        out
    }

    fn check_decision_model(&self, provider: &str, model: &str) -> DecisionModelCheck {
        let raw_model = model.trim().to_ascii_lowercase();
        if raw_model.is_empty() {
            return DecisionModelCheck::Unknown {
                supported_examples: self.supported_decision_examples(provider),
            };
        }
        let norm_prov = normalize_provider(provider);

        // 1. Built-in hosted decision-rs alias for this provider.
        if is_builtin_decision_model(norm_prov, &raw_model) {
            return DecisionModelCheck::Supported;
        }

        // 2. Direct provider lookup in models.dev.
        if let Some(models) = self.providers.get(norm_prov)
            && let Some(entry) = lookup_in_provider(models, &raw_model)
        {
            if entry.is_decision() {
                return DecisionModelCheck::Supported;
            }
            return DecisionModelCheck::KnownNonDecision {
                detected_type: entry.effective_type().to_owned(),
                supported_examples: self.supported_decision_examples(provider),
            };
        }

        // 3. Cross-provider check: if it's a known model in another primary provider (e.g.
        // `claude-sonnet-4-5` or `gpt-5.4-mini` passed to `gemini_decision`, or `openai/gpt-5.4-mini`
        // passed to `openrouter_decision`), reject as incompatible.
        if let Some(entry) = self.lookup_entry("", &raw_model) {
            let detected = if entry.is_decision() {
                "decision model for another provider".to_owned()
            } else {
                entry.effective_type().to_owned()
            };
            return DecisionModelCheck::KnownNonDecision {
                detected_type: detected,
                supported_examples: self.supported_decision_examples(provider),
            };
        }

        // 4. Built-in decision model belonging exclusively to a different provider.
        for other in ["openai", "google", "typesafe", "openrouter", "cloudflare-workers-ai"] {
            if other != norm_prov && is_builtin_decision_model(other, &raw_model) {
                return DecisionModelCheck::KnownNonDecision {
                    detected_type: format!("decision model for `{other}`"),
                    supported_examples: self.supported_decision_examples(provider),
                };
            }
        }

        DecisionModelCheck::Unknown {
            supported_examples: self.supported_decision_examples(provider),
        }
    }

    fn check_llm_model(&self, model: &str) -> LlmModelCheck {
        let raw_model = model.trim().to_ascii_lowercase();
        if raw_model.is_empty() {
            return LlmModelCheck::Unknown;
        }

        // Explicit `provider/model` (e.g. `openrouter` or `openai/gpt-5.4-mini`).
        if let Some((prefix, rest)) = raw_model.split_once('/') {
            let norm_prefix = normalize_provider(prefix);
            if let Some(models) = self.providers.get(norm_prefix)
                && let Some(entry) = lookup_in_provider(models, rest)
            {
                return if entry.is_chat() {
                    LlmModelCheck::Supported {
                        deprecated: entry.is_deprecated(),
                    }
                } else {
                    LlmModelCheck::KnownNonChat {
                        detected_type: entry.effective_type().to_owned(),
                    }
                };
            }
            if let Some(models) = self.providers.get("openrouter")
                && let Some(entry) = lookup_in_provider(models, &raw_model)
            {
                return if entry.is_chat() {
                    LlmModelCheck::Supported {
                        deprecated: entry.is_deprecated(),
                    }
                } else {
                    LlmModelCheck::KnownNonChat {
                        detected_type: entry.effective_type().to_owned(),
                    }
                };
            }
        }

        // Infer primary provider from model prefix first so e.g. `gpt-6-luna` checks `openai`.
        let inferred = infer_llm_provider_prefix(&raw_model);
        if let Some(prov) = inferred
            && let Some(models) = self.providers.get(prov)
            && let Some(entry) = lookup_in_provider(models, &raw_model)
        {
            return if entry.is_chat() {
                LlmModelCheck::Supported {
                    deprecated: entry.is_deprecated(),
                }
            } else {
                LlmModelCheck::KnownNonChat {
                    detected_type: entry.effective_type().to_owned(),
                }
            };
        }

        // Fallback across primary providers.
        if let Some(entry) = self.lookup_entry("", &raw_model) {
            return if entry.is_chat() {
                LlmModelCheck::Supported {
                    deprecated: entry.is_deprecated(),
                }
            } else {
                LlmModelCheck::KnownNonChat {
                    detected_type: entry.effective_type().to_owned(),
                }
            };
        }

        // Pure built-in decision-only aliases not indexed under a top-level provider key.
        if is_pure_builtin_decision_model(&raw_model) {
            return LlmModelCheck::KnownNonChat {
                detected_type: "decision".to_owned(),
            };
        }

        LlmModelCheck::Unknown
    }
}

fn infer_llm_provider_prefix(model_lower: &str) -> Option<&'static str> {
    if model_lower.starts_with("claude") {
        Some("anthropic")
    } else if model_lower.starts_with("gpt-")
        || model_lower.starts_with("o1")
        || model_lower.starts_with("o3")
        || model_lower.starts_with("o4")
        || model_lower.starts_with("chatgpt-")
    {
        Some("openai")
    } else if model_lower.starts_with("gemini") {
        Some("google")
    } else if model_lower.starts_with("deepseek") {
        Some("deepseek")
    } else if model_lower.starts_with("grok") {
        Some("xai")
    } else {
        None
    }
}

fn lookup_in_provider<'a>(
    models: &'a HashMap<String, CatalogEntry>,
    raw_model: &str,
) -> Option<&'a CatalogEntry> {
    if let Some(e) = models.get(raw_model) {
        return Some(e);
    }
    // Try stripping a `provider/` prefix if present (when querying the lab provider directly).
    if let Some((_, rest)) = raw_model.split_once('/')
        && let Some(e) = models.get(rest)
    {
        return Some(e);
    }
    // Try stripping trailing date suffix like `-20250929`, `-2024-08-06`, or `@20250929`.
    if let Some(stripped) = strip_date_suffix(raw_model)
        && let Some(e) = models.get(stripped)
    {
        return Some(e);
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

/// Parses raw `https://models.dev/api.json?type=all` into our compact catalog representation.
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
            let model_type_raw = model_val
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let is_decision = model_type_raw.is_some_and(|t| t.eq_ignore_ascii_case("decision"));
            let cost_obj = model_val.get("cost").and_then(Value::as_object);
            let input_opt = cost_obj.and_then(|c| c.get("input")).and_then(Value::as_f64);
            let output_opt = cost_obj
                .and_then(|c| c.get("output"))
                .and_then(Value::as_f64);
            if !is_decision && input_opt.is_none() && output_opt.is_none() {
                continue;
            }
            let model_type = model_type_raw
                .filter(|t| !t.eq_ignore_ascii_case("chat"))
                .map(str::to_owned);
            let release_date = model_val
                .get("release_date")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let status = model_val
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let tool_call = model_val
                .get("tool_call")
                .and_then(Value::as_bool)
                .filter(|&b| b);
            let structured_output = model_val
                .get("structured_output")
                .and_then(Value::as_bool)
                .filter(|&b| b);
            let reasoning = model_val
                .get("reasoning")
                .and_then(Value::as_bool)
                .filter(|&b| b);
            let input_modalities = model_val
                .get("modalities")
                .and_then(|m| m.get("input"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .filter(|mods| !mods.is_empty() && mods.as_slice() != ["text"]);
            let limit_obj = model_val.get("limit").and_then(Value::as_object);
            let context_limit = limit_obj
                .and_then(|l| l.get("context"))
                .and_then(Value::as_u64);
            let output_limit = limit_obj
                .and_then(|l| l.get("output"))
                .and_then(Value::as_u64);

            let entry = CompactModelEntry {
                input: input_opt.unwrap_or(0.0),
                output: output_opt.unwrap_or(0.0),
                cache_read: cost_obj
                    .and_then(|c| c.get("cache_read"))
                    .and_then(Value::as_f64),
                cache_write: cost_obj
                    .and_then(|c| c.get("cache_write"))
                    .and_then(Value::as_f64),
                model_type,
                release_date,
                status,
                tool_call,
                structured_output,
                reasoning,
                input_modalities,
                context_limit,
                output_limit,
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

    /// Validates whether `(provider, model)` is compatible with hosted `@starness/decide`.
    pub fn check_decision_model(&self, provider: &str, model: &str) -> DecisionModelCheck {
        self.maybe_spawn_background_refresh();
        let guard = self
            .catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.check_decision_model(provider, model)
    }

    /// Validates whether `model` is compatible with hosted `@starness/llm`.
    pub fn check_llm_model(&self, model: &str) -> LlmModelCheck {
        self.maybe_spawn_background_refresh();
        let guard = self
            .catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.check_llm_model(model)
    }

    /// Lists models from the active `models.dev` catalog matching `filter`, sorted by release date
    /// descending (then provider, then model ID).
    pub fn list_models(&self, filter: &ModelListFilter) -> Vec<ModelCatalogRow> {
        self.maybe_spawn_background_refresh();
        let guard = self
            .catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let allowed_providers: Vec<String> = if filter.all_providers {
            Vec::new()
        } else if !filter.providers.is_empty() {
            filter
                .providers
                .iter()
                .map(|p| normalize_provider(p).to_owned())
                .collect()
        } else {
            PRIMARY_STARNESS_PROVIDERS
                .iter()
                .map(|p| (*p).to_owned())
                .collect()
        };

        let wants_decision_cap = filter
            .capabilities
            .iter()
            .any(|c| c.eq_ignore_ascii_case("decision"));
        let effective_type = filter
            .model_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if wants_decision_cap { "decision" } else { "chat" })
            .to_ascii_lowercase();

        let search_lower = filter
            .search
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut rows: Vec<ModelCatalogRow> = Vec::new();
        let mut seen_keys: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();

        for (prov, models) in &guard.providers {
            if !allowed_providers.is_empty() && !allowed_providers.iter().any(|p| p == prov) {
                continue;
            }
            for entry in models.values() {
                let supports_decisions =
                    entry.is_decision() || is_builtin_decision_model(prov, &entry.id.to_ascii_lowercase());
                let row = entry.to_row(prov, supports_decisions);
                if row_matches_filter(
                    &row,
                    &effective_type,
                    &filter.capabilities,
                    search_lower.as_deref(),
                    filter.include_deprecated,
                    filter.include_dated_aliases,
                ) {
                    seen_keys.insert((prov.clone(), entry.id.to_ascii_lowercase()));
                    rows.push(row);
                }
            }
        }

        // Inject built-in hosted decision models (e.g. `openai/gpt-6-luna`, `google/gemini-decision-1`,
        // `typesafe/jev-1.14.0`) when listing decision or all models so agents always discover them.
        if effective_type == "decision" || effective_type == "all" {
            for row in synthetic_builtin_decision_rows(&guard) {
                if !allowed_providers.is_empty()
                    && !allowed_providers.iter().any(|p| p == &row.provider)
                {
                    continue;
                }
                let key = (row.provider.clone(), row.model.to_ascii_lowercase());
                if seen_keys.contains(&key) {
                    continue;
                }
                if row_matches_filter(
                    &row,
                    &effective_type,
                    &filter.capabilities,
                    search_lower.as_deref(),
                    filter.include_deprecated,
                    filter.include_dated_aliases,
                ) {
                    seen_keys.insert(key);
                    rows.push(row);
                }
            }
        }

        rows.sort_by(|a, b| {
            // When listing decision models across providers, surface direct native providers
            // (`openai`, `google`, `typesafe`, `cloudflare-workers-ai`) ahead of aggregators (`openrouter`)
            // so built-in hosted decision models are never buried past the default `--limit`.
            let tier_cmp = if effective_type == "decision" {
                let tier = |p: &str| match p {
                    "openai" => 0,
                    "google" => 1,
                    "typesafe" => 2,
                    "cloudflare-workers-ai" => 3,
                    _ => 4,
                };
                tier(&a.provider).cmp(&tier(&b.provider))
            } else {
                std::cmp::Ordering::Equal
            };
            let da = a.release_date.as_deref().unwrap_or("");
            let db = b.release_date.as_deref().unwrap_or("");
            tier_cmp
                .then_with(|| db.cmp(da))
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.model.cmp(&b.model))
        });

        if filter.limit > 0 && rows.len() > filter.limit {
            rows.truncate(filter.limit);
        }
        rows
    }

    /// Looks up full catalog metadata for a model identifier (optionally scoped to `provider`).
    pub fn lookup_model(&self, provider: Option<&str>, model: &str) -> Vec<ModelCatalogRow> {
        self.maybe_spawn_background_refresh();
        let guard = self
            .catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let raw = model.trim().to_ascii_lowercase();
        if raw.is_empty() {
            return Vec::new();
        }
        let norm_prov = provider.map(normalize_provider);
        let mut rows = Vec::new();
        let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();

        for (prov, models) in &guard.providers {
            if let Some(p) = norm_prov
                && prov != p
            {
                continue;
            }
            if let Some(entry) = lookup_in_provider(models, &raw) {
                let key = (prov.clone(), entry.id.to_ascii_lowercase());
                if seen.insert(key) {
                    let supports_decisions = entry.is_decision()
                        || is_builtin_decision_model(prov, &entry.id.to_ascii_lowercase());
                    rows.push(entry.to_row(prov, supports_decisions));
                }
            }
        }

        for synth in synthetic_builtin_decision_rows(&guard) {
            if let Some(p) = norm_prov
                && synth.provider != p
            {
                continue;
            }
            if synth.model.eq_ignore_ascii_case(&raw)
                || format!("{}/{}", synth.provider, synth.model).eq_ignore_ascii_case(&raw)
            {
                let key = (synth.provider.clone(), synth.model.to_ascii_lowercase());
                if seen.insert(key) {
                    rows.push(synth);
                }
            }
        }

        // Prioritize primary providers first, then alphabetical.
        rows.sort_by(|a, b| {
            let pa = PRIMARY_STARNESS_PROVIDERS
                .iter()
                .position(|p| *p == a.provider)
                .unwrap_or(usize::MAX);
            let pb = PRIMARY_STARNESS_PROVIDERS
                .iter()
                .position(|p| *p == b.provider)
                .unwrap_or(usize::MAX);
            pa.cmp(&pb)
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.model.cmp(&b.model))
        });
        rows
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

fn row_matches_filter(
    row: &ModelCatalogRow,
    effective_type: &str,
    capabilities: &[String],
    search_lower: Option<&str>,
    include_deprecated: bool,
    include_dated_aliases: bool,
) -> bool {
    if !include_deprecated
        && row
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("deprecated"))
    {
        return false;
    }
    if !include_dated_aliases && strip_date_suffix(&row.model.to_ascii_lowercase()).is_some() {
        return false;
    }
    if effective_type != "all" {
        if effective_type == "decision" {
            if !row.supports_decisions {
                return false;
            }
        } else if !row.model_type.eq_ignore_ascii_case(effective_type) {
            return false;
        }
    }
    for cap in capabilities {
        match cap.trim().to_ascii_lowercase().as_str() {
            "structured_output" | "structured" | "schema" => {
                if !row.structured_output {
                    return false;
                }
            }
            "tool_call" | "tools" => {
                if !row.tool_call {
                    return false;
                }
            }
            "reasoning" | "thinking" => {
                if !row.reasoning {
                    return false;
                }
            }
            "vision" | "image" => {
                if !row
                    .input_modalities
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case("image"))
                {
                    return false;
                }
            }
            "pdf" => {
                if !row
                    .input_modalities
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case("pdf"))
                {
                    return false;
                }
            }
            "decision" | "decisions" if !row.supports_decisions => {
                return false;
            }
            _ => {}
        }
    }
    if let Some(q) = search_lower {
        let combined = format!("{}/{}", row.provider, row.model).to_ascii_lowercase();
        if !combined.contains(q) {
            return false;
        }
    }
    true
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

    #[test]
    fn decision_and_llm_model_validation_checks_catalog_and_builtins() {
        let svc = PricingService::global();

        // Supported hosted decision models
        assert_eq!(
            svc.check_decision_model("openai", "gpt-6-luna"),
            DecisionModelCheck::Supported
        );
        assert_eq!(
            svc.check_decision_model("gemini", "gemini-decision-1"),
            DecisionModelCheck::Supported
        );
        assert_eq!(
            svc.check_decision_model("typesafe", "jev-1.14.0"),
            DecisionModelCheck::Supported
        );
        assert_eq!(
            svc.check_decision_model("openrouter", "typesafe/jev-1.14"),
            DecisionModelCheck::Supported
        );
        assert_eq!(
            svc.check_decision_model("openrouter", "baseten/mammoth-1"),
            DecisionModelCheck::Supported
        );
        assert_eq!(
            svc.check_decision_model("cloudflare", "clef"),
            DecisionModelCheck::Supported
        );

        // Known non-decision chat models must be rejected
        assert!(matches!(
            svc.check_decision_model("openai", "gpt-5.4-mini"),
            DecisionModelCheck::KnownNonDecision { .. }
        ));
        assert!(matches!(
            svc.check_decision_model("openai", "gpt-5.4"),
            DecisionModelCheck::KnownNonDecision { .. }
        ));
        assert!(matches!(
            svc.check_decision_model("gemini", "gemini-2.5-flash"),
            DecisionModelCheck::KnownNonDecision { .. }
        ));

        // Unknown future model returns Unknown (non-blocking)
        assert!(matches!(
            svc.check_decision_model("openai", "gpt-99-future-decision"),
            DecisionModelCheck::Unknown { .. }
        ));

        // LLM checks: dual-mode gpt-6-luna and chat models pass; pure decision models rejected
        assert!(matches!(
            svc.check_llm_model("gpt-6-luna"),
            LlmModelCheck::Supported { .. }
        ));
        assert!(matches!(
            svc.check_llm_model("gpt-5.4-mini"),
            LlmModelCheck::Supported { .. }
        ));
        assert!(matches!(
            svc.check_llm_model("typesafe/jev-1.14"),
            LlmModelCheck::KnownNonChat { .. }
        ));
        assert!(matches!(
            svc.check_llm_model("jev-1.14.0"),
            LlmModelCheck::KnownNonChat { .. }
        ));
        assert_eq!(
            svc.check_llm_model("my-local-llama-99b"),
            LlmModelCheck::Unknown
        );
    }

    #[test]
    fn list_models_filters_by_type_capability_and_provider() {
        let svc = PricingService::global();

        let decision_rows = svc.list_models(&ModelListFilter {
            model_type: Some("decision".to_owned()),
            limit: 50,
            ..Default::default()
        });
        assert!(
            decision_rows
                .iter()
                .any(|r| r.provider == "openai" && r.model == "gpt-6-luna"),
            "expected openai/gpt-6-luna in decision models list"
        );
        assert!(
            decision_rows
                .iter()
                .any(|r| r.provider == "openrouter" && r.model == "typesafe/jev-1.14"),
            "expected openrouter/typesafe/jev-1.14 in decision models list"
        );

        let openai_chat = svc.list_models(&ModelListFilter {
            providers: vec!["openai".to_owned()],
            capabilities: vec!["structured_output".to_owned()],
            limit: 20,
            ..Default::default()
        });
        assert!(!openai_chat.is_empty());
        assert!(openai_chat.iter().all(|r| r.provider == "openai" && r.structured_output));
    }

    #[test]
    fn parse_raw_models_dev_preserves_decision_type_and_metadata() {
        let raw = r#"{
            "openrouter": {
                "models": {
                    "typesafe/jev-1.14": {
                        "type": "decision",
                        "release_date": "2026-10-01",
                        "cost": {"input": 0.042, "output": 0}
                    }
                }
            },
            "openai": {
                "models": {
                    "gpt-5.4-mini": {
                        "release_date": "2026-03-17",
                        "tool_call": true,
                        "structured_output": true,
                        "reasoning": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "limit": {"context": 400000, "output": 128000},
                        "cost": {"input": 0.75, "output": 4.5, "cache_read": 0.075}
                    }
                }
            }
        }"#;
        let compact = parse_raw_models_dev(raw, 12345).expect("parse should succeed");
        let jev = &compact.providers["openrouter"]["typesafe/jev-1.14"];
        assert_eq!(jev.model_type.as_deref(), Some("decision"));
        assert_eq!(jev.release_date.as_deref(), Some("2026-10-01"));

        let mini = &compact.providers["openai"]["gpt-5.4-mini"];
        assert_eq!(mini.model_type, None); // default chat omitted for compactness
        assert_eq!(mini.structured_output, Some(true));
        assert_eq!(mini.context_limit, Some(400_000));
    }
}
