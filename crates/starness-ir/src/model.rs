use std::fmt;

use serde::{Deserialize, Serialize};

use crate::usage::ModelPricing;

/// Canonical AI provider identifiers used across `models.dev`, `@starness/llm`, and `@starness/decide`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ProviderId {
    Anthropic,
    OpenAi,
    Google,
    DeepSeek,
    XAi,
    FireworksAi,
    Mistral,
    Crusoe,
    OpenRouter,
    CloudflareWorkersAi,
    TypeSafe,
    Other(String),
}

impl ProviderId {
    /// Primary providers natively routable by `@starness/llm` and `@starness/decide`.
    pub const PRIMARY: &'static [ProviderId] = &[
        Self::Anthropic,
        Self::OpenAi,
        Self::Google,
        Self::DeepSeek,
        Self::XAi,
        Self::FireworksAi,
        Self::Mistral,
        Self::Crusoe,
        Self::OpenRouter,
        Self::CloudflareWorkersAi,
        Self::TypeSafe,
    ];

    /// Parses and normalizes a provider name or alias into a canonical [`ProviderId`].
    pub fn parse(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "anthropic" | "claude" => Self::Anthropic,
            "openai" => Self::OpenAi,
            "google" | "gemini" | "google-ai-studio" => Self::Google,
            "deepseek" => Self::DeepSeek,
            "xai" | "x-ai" | "grok" => Self::XAi,
            "fireworks" | "fireworks-ai" | "fireworks_ai" => Self::FireworksAi,
            "mistral" | "mistralai" | "mistral-ai" => Self::Mistral,
            "crusoe" | "crusoecloud" | "crusoe-cloud" => Self::Crusoe,
            "openrouter" => Self::OpenRouter,
            "cloudflare" | "cloudflare-workers-ai" | "workers-ai" | "cf" => {
                Self::CloudflareWorkersAi
            }
            "typesafe" | "jev" => Self::TypeSafe,
            "together" | "togetherai" | "together-ai" => Self::Other("togetherai".to_owned()),
            "bedrock" | "amazon-bedrock" => Self::Other("amazon-bedrock".to_owned()),
            "vertex" | "google-vertex" => Self::Other("google-vertex".to_owned()),
            _ => Self::Other(lower),
        }
    }

    /// Canonical `models.dev` provider key.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Google => "google",
            Self::DeepSeek => "deepseek",
            Self::XAi => "xai",
            Self::FireworksAi => "fireworks-ai",
            Self::Mistral => "mistral",
            Self::Crusoe => "crusoe",
            Self::OpenRouter => "openrouter",
            Self::CloudflareWorkersAi => "cloudflare-workers-ai",
            Self::TypeSafe => "typesafe",
            Self::Other(s) => s.as_str(),
        }
    }

    /// Returns the static canonical key for built-in primary providers.
    pub const fn as_static_str(&self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some("anthropic"),
            Self::OpenAi => Some("openai"),
            Self::Google => Some("google"),
            Self::DeepSeek => Some("deepseek"),
            Self::XAi => Some("xai"),
            Self::FireworksAi => Some("fireworks-ai"),
            Self::Mistral => Some("mistral"),
            Self::Crusoe => Some("crusoe"),
            Self::OpenRouter => Some("openrouter"),
            Self::CloudflareWorkersAi => Some("cloudflare-workers-ai"),
            Self::TypeSafe => Some("typesafe"),
            Self::Other(_) => None,
        }
    }

    pub fn is_primary(&self) -> bool {
        !matches!(self, Self::Other(_))
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Other(s) if s.is_empty())
    }

    /// Sort priority for `models list --type decision` (native direct providers before aggregators).
    pub const fn decision_list_tier(&self) -> u8 {
        match self {
            Self::OpenAi => 0,
            Self::Google => 1,
            Self::TypeSafe => 2,
            Self::CloudflareWorkersAi => 3,
            _ => 4,
        }
    }

    /// Infers the primary provider from a bare `@starness/llm` model prefix.
    pub fn infer_for_llm_model(model: &str) -> Option<Self> {
        let lower = model.trim().to_ascii_lowercase();
        if lower.starts_with("claude") {
            Some(Self::Anthropic)
        } else if lower.starts_with("gpt-")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
            || lower.starts_with("chatgpt-")
        {
            Some(Self::OpenAi)
        } else if lower.starts_with("gemini") {
            Some(Self::Google)
        } else if lower.starts_with("deepseek") {
            Some(Self::DeepSeek)
        } else if lower.starts_with("grok") {
            Some(Self::XAi)
        } else if lower.starts_with("accounts/fireworks/") {
            Some(Self::FireworksAi)
        } else if lower.starts_with("mistral")
            || lower.starts_with("ministral")
            || lower.starts_with("magistral")
            || lower.starts_with("codestral")
            || lower.starts_with("devstral")
            || lower.starts_with("pixtral")
            || lower.starts_with("mixtral")
        {
            Some(Self::Mistral)
        } else {
            None
        }
    }

    /// Mirrors `@starness/decide`'s `decision_model(model)` provider auto-inference.
    pub fn infer_for_decision_model(model: &str) -> Self {
        let lower = model.trim().to_ascii_lowercase();
        if lower.starts_with("gemini") {
            Self::Google
        } else if lower.contains('/') {
            Self::OpenRouter
        } else {
            Self::OpenAi
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed model identifier with optional canonical provider namespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelId {
    pub provider: Option<ProviderId>,
    pub name: String,
}

impl ModelId {
    /// Splits `provider/model` once into a normalized [`ProviderId`] and model name.
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self {
                provider: None,
                name: String::new(),
            };
        }
        if let Some((prefix, rest)) = trimmed.split_once('/') {
            let p = prefix.trim();
            let n = rest.trim();
            if !p.is_empty() && !n.is_empty() {
                return Self {
                    provider: Some(ProviderId::parse(p)),
                    name: n.to_owned(),
                };
            }
        }
        Self {
            provider: None,
            name: trimmed.to_owned(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.name.is_empty()
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.provider {
            Some(p) => write!(f, "{}/{}", p.as_str(), self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// Capability profile for a model across chat (`@starness/llm`) and decision (`@starness/decide`) modes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub supports_chat: bool,
    pub supports_decisions: bool,
    pub tool_call: bool,
    pub structured_output: bool,
    pub reasoning: bool,
    pub input_modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u64>,
}

/// Const-constructible pricing rates used in [`BUILTIN_MODEL_OVERRIDES`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StaticModelPricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_read_per_million: Option<f64>,
    pub cache_write_per_million: Option<f64>,
}

impl From<StaticModelPricing> for ModelPricing {
    fn from(p: StaticModelPricing) -> Self {
        Self {
            input_per_million: p.input_per_million,
            output_per_million: p.output_per_million,
            cache_read_per_million: p.cache_read_per_million,
            cache_write_per_million: p.cache_write_per_million,
        }
    }
}

/// Single declarative override entry describing a built-in hosted model across chat and decision APIs.
#[derive(Debug, Clone)]
pub struct BuiltinModelOverride {
    pub provider: ProviderId,
    pub canonical_id: &'static str,
    pub aliases: &'static [&'static str],
    pub supports_chat: bool,
    pub supports_decisions: bool,
    pub pricing_source: Option<(ProviderId, &'static str)>,
    pub fallback_pricing: Option<StaticModelPricing>,
    pub fallback_input_modalities: &'static [&'static str],
    pub borrow_modalities_from_source: bool,
    pub surface_synthetic_decision_row: bool,
}

impl BuiltinModelOverride {
    /// Returns `true` if `model_lower` matches this override's canonical ID or any alias.
    pub fn matches_model(&self, model_lower: &str) -> bool {
        self.canonical_id == model_lower || self.aliases.contains(&model_lower)
    }

    /// Returns `true` if `model_lower` matches this override bare or qualified with its provider prefix.
    pub fn matches_model_or_qualified(&self, model_lower: &str) -> bool {
        if self.matches_model(model_lower) {
            return true;
        }
        let Some((prefix, rest)) = model_lower.split_once('/') else {
            return false;
        };
        ProviderId::parse(prefix) == self.provider && self.matches_model(rest)
    }
}

/// Authoritative registry of built-in dual-mode and direct-endpoint decision models not fully
/// represented in `models.dev` under their native provider keys.
pub const BUILTIN_MODEL_OVERRIDES: &[BuiltinModelOverride] = &[
    BuiltinModelOverride {
        provider: ProviderId::OpenAi,
        canonical_id: "gpt-6-luna",
        aliases: &[],
        supports_chat: true,
        supports_decisions: true,
        pricing_source: Some((ProviderId::OpenAi, "gpt-6-luna")),
        fallback_pricing: Some(StaticModelPricing {
            input_per_million: 0.1,
            output_per_million: 0.5,
            cache_read_per_million: Some(0.01),
            cache_write_per_million: Some(0.125),
        }),
        fallback_input_modalities: &["text", "image"],
        borrow_modalities_from_source: true,
        surface_synthetic_decision_row: true,
    },
    BuiltinModelOverride {
        provider: ProviderId::Google,
        canonical_id: "gemini-decision-2",
        aliases: &["gemini-decision-1"],
        supports_chat: false,
        supports_decisions: true,
        pricing_source: Some((ProviderId::OpenRouter, "google/gemini-decision-2")),
        fallback_pricing: Some(StaticModelPricing {
            input_per_million: 0.1,
            output_per_million: 0.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
        }),
        fallback_input_modalities: &["text", "image"],
        borrow_modalities_from_source: false,
        surface_synthetic_decision_row: true,
    },
    BuiltinModelOverride {
        provider: ProviderId::TypeSafe,
        canonical_id: "jev-1.16.0",
        aliases: &[
            "jev-1.16",
            "jev-1.15.0",
            "jev-1.15",
            "jev-1.14.0",
            "jev-1.14",
            "jev-1.13.0",
            "jev-1.13",
        ],
        supports_chat: false,
        supports_decisions: true,
        pricing_source: Some((ProviderId::OpenRouter, "typesafe/jev-1.16")),
        fallback_pricing: Some(StaticModelPricing {
            input_per_million: 0.021,
            output_per_million: 0.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
        }),
        fallback_input_modalities: &["text"],
        borrow_modalities_from_source: false,
        surface_synthetic_decision_row: true,
    },
    BuiltinModelOverride {
        provider: ProviderId::TypeSafe,
        canonical_id: "jev-latest",
        aliases: &[],
        supports_chat: false,
        supports_decisions: true,
        pricing_source: Some((ProviderId::OpenRouter, "typesafe/jev-1.16")),
        fallback_pricing: Some(StaticModelPricing {
            input_per_million: 0.021,
            output_per_million: 0.0,
            cache_read_per_million: None,
            cache_write_per_million: None,
        }),
        fallback_input_modalities: &["text"],
        borrow_modalities_from_source: false,
        surface_synthetic_decision_row: true,
    },
    BuiltinModelOverride {
        provider: ProviderId::OpenRouter,
        canonical_id: "typesafe/jev-1.16",
        aliases: &[
            "typesafe/jev-1.15",
            "typesafe/jev-1.14",
            "typesafe/jev-1.13",
            "~typesafe/jev-latest",
        ],
        supports_chat: false,
        supports_decisions: true,
        pricing_source: None,
        fallback_pricing: None,
        fallback_input_modalities: &["text"],
        borrow_modalities_from_source: false,
        surface_synthetic_decision_row: false,
    },
    BuiltinModelOverride {
        provider: ProviderId::CloudflareWorkersAi,
        // Keep `clef` (rolling alias) as canonical default: `decision-rs` 0.7/0.8 only accepts
        // `clef`, `clef-flash`, and `clef-omni` for hosted Cloudflare Workers AI calls.
        canonical_id: "clef",
        aliases: &[
            "clef-2",
            "clef-flash",
            "clef-omni",
            "@cf/cloudflare/clef",
            "@cf/cloudflare/clef-2",
            "@cf/cloudflare/clef-flash",
            "@cf/cloudflare/clef-omni",
        ],
        supports_chat: false,
        supports_decisions: true,
        pricing_source: None,
        fallback_pricing: None,
        fallback_input_modalities: &["text"],
        borrow_modalities_from_source: false,
        surface_synthetic_decision_row: false,
    },
];

/// Returns the default decision model ID for `provider`, derived from the first
/// decision-capable entry in [`BUILTIN_MODEL_OVERRIDES`] for that provider.
pub fn default_decision_model_for_provider(provider: &ProviderId) -> Option<&'static str> {
    BUILTIN_MODEL_OVERRIDES
        .iter()
        .find(|entry| entry.supports_decisions && &entry.provider == provider)
        .map(|entry| entry.canonical_id)
}

/// Returns canonical IDs and aliases of built-in decision-capable models for `provider`.
pub fn builtin_decision_model_ids(provider: &ProviderId) -> Vec<&'static str> {
    let mut out = Vec::new();
    for entry in BUILTIN_MODEL_OVERRIDES {
        if entry.supports_decisions && &entry.provider == provider {
            out.push(entry.canonical_id);
            out.extend_from_slice(entry.aliases);
        }
    }
    out
}

/// Returns `true` if `model` is a built-in decision-capable model on `provider`.
pub fn is_builtin_decision_model(provider: &ProviderId, model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    BUILTIN_MODEL_OVERRIDES
        .iter()
        .any(|entry| entry.supports_decisions && &entry.provider == provider && entry.matches_model(&lower))
}

/// Returns `true` if `model` is a built-in decision-only model that cannot serve `@starness/llm` chat.
pub fn is_pure_builtin_decision_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    BUILTIN_MODEL_OVERRIDES
        .iter()
        .any(|entry| !entry.supports_chat && entry.supports_decisions && entry.matches_model_or_qualified(&lower))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_id_parses_aliases_and_preserves_canonical_keys() {
        assert_eq!(ProviderId::parse("gemini"), ProviderId::Google);
        assert_eq!(ProviderId::parse("Google"), ProviderId::Google);
        assert_eq!(ProviderId::Google.as_str(), "google");

        assert_eq!(ProviderId::parse("jev"), ProviderId::TypeSafe);
        assert_eq!(ProviderId::parse("typesafe"), ProviderId::TypeSafe);
        assert_eq!(ProviderId::TypeSafe.as_str(), "typesafe");

        assert_eq!(ProviderId::parse("cf"), ProviderId::CloudflareWorkersAi);
        assert_eq!(
            ProviderId::parse("cloudflare"),
            ProviderId::CloudflareWorkersAi
        );
        assert_eq!(
            ProviderId::CloudflareWorkersAi.as_str(),
            "cloudflare-workers-ai"
        );

        assert_eq!(ProviderId::parse("claude"), ProviderId::Anthropic);
        assert_eq!(ProviderId::parse("x-ai"), ProviderId::XAi);
        assert_eq!(ProviderId::parse("fireworks"), ProviderId::FireworksAi);
        assert_eq!(ProviderId::parse("fireworks-ai"), ProviderId::FireworksAi);
        assert_eq!(ProviderId::parse("fireworks_ai"), ProviderId::FireworksAi);
        assert_eq!(ProviderId::FireworksAi.as_str(), "fireworks-ai");
        assert_eq!(ProviderId::FireworksAi.as_static_str(), Some("fireworks-ai"));
        assert!(ProviderId::FireworksAi.is_primary());
        assert!(ProviderId::PRIMARY.contains(&ProviderId::FireworksAi));
        assert_eq!(ProviderId::parse("mistral"), ProviderId::Mistral);
        assert_eq!(ProviderId::parse("mistral-ai"), ProviderId::Mistral);
        assert_eq!(ProviderId::Mistral.as_str(), "mistral");
        assert_eq!(ProviderId::Mistral.as_static_str(), Some("mistral"));
        assert!(ProviderId::Mistral.is_primary());
        assert!(ProviderId::PRIMARY.contains(&ProviderId::Mistral));
        assert_eq!(ProviderId::parse("crusoe"), ProviderId::Crusoe);
        assert_eq!(ProviderId::parse("crusoe-cloud"), ProviderId::Crusoe);
        assert_eq!(ProviderId::Crusoe.as_str(), "crusoe");
        assert_eq!(ProviderId::Crusoe.as_static_str(), Some("crusoe"));
        assert!(ProviderId::Crusoe.is_primary());
        assert!(ProviderId::PRIMARY.contains(&ProviderId::Crusoe));
        assert!(ProviderId::Google.is_primary());
        assert!(!ProviderId::parse("groq").is_primary());
    }

    #[test]
    fn provider_inference_matches_llm_and_decision_rules() {
        assert_eq!(
            ProviderId::infer_for_llm_model("gpt-6-luna"),
            Some(ProviderId::OpenAi)
        );
        assert_eq!(
            ProviderId::infer_for_llm_model("claude-sonnet-4-5"),
            Some(ProviderId::Anthropic)
        );
        assert_eq!(
            ProviderId::infer_for_llm_model("gemini-2.5-flash"),
            Some(ProviderId::Google)
        );
        assert_eq!(
            ProviderId::infer_for_llm_model("deepseek-flash"),
            Some(ProviderId::DeepSeek)
        );
        assert_eq!(
            ProviderId::infer_for_llm_model("grok-4.6"),
            Some(ProviderId::XAi)
        );
        assert_eq!(
            ProviderId::infer_for_llm_model("accounts/fireworks/models/qwen3p8-max"),
            Some(ProviderId::FireworksAi)
        );
        assert_eq!(
            ProviderId::infer_for_llm_model("mistral-large-2512"),
            Some(ProviderId::Mistral)
        );
        assert_eq!(
            ProviderId::infer_for_llm_model("codestral-latest"),
            Some(ProviderId::Mistral)
        );
        assert_eq!(ProviderId::infer_for_llm_model("custom-llama"), None);

        assert_eq!(
            ProviderId::infer_for_decision_model("gemini-decision-1"),
            ProviderId::Google
        );
        assert_eq!(
            ProviderId::infer_for_decision_model("typesafe/jev-1.14"),
            ProviderId::OpenRouter
        );
        assert_eq!(
            ProviderId::infer_for_decision_model("gpt-6-luna"),
            ProviderId::OpenAi
        );
    }

    #[test]
    fn model_id_splits_once_and_formats_canonically() {
        let qualified = ModelId::parse("gemini/gemini-decision-1");
        assert_eq!(qualified.provider, Some(ProviderId::Google));
        assert_eq!(qualified.name, "gemini-decision-1");
        assert_eq!(qualified.to_string(), "google/gemini-decision-1");

        let nested = ModelId::parse("openrouter/typesafe/jev-1.14");
        assert_eq!(nested.provider, Some(ProviderId::OpenRouter));
        assert_eq!(nested.name, "typesafe/jev-1.14");
        assert_eq!(nested.to_string(), "openrouter/typesafe/jev-1.14");

        let bare = ModelId::parse("  gpt-6-luna  ");
        assert_eq!(bare.provider, None);
        assert_eq!(bare.name, "gpt-6-luna");
        assert_eq!(bare.to_string(), "gpt-6-luna");

        assert!(ModelId::parse("   ").is_empty());
    }

    #[test]
    fn builtin_overrides_encode_dual_mode_luna_and_pure_decision_models() {
        assert!(is_builtin_decision_model(&ProviderId::OpenAi, "gpt-6-luna"));
        assert!(!is_pure_builtin_decision_model("gpt-6-luna"));

        assert!(is_builtin_decision_model(
            &ProviderId::Google,
            "gemini-decision-2"
        ));
        assert!(is_builtin_decision_model(
            &ProviderId::Google,
            "gemini-decision-1"
        ));
        assert!(is_pure_builtin_decision_model("gemini-decision-2"));
        assert!(is_pure_builtin_decision_model("gemini-decision-1"));
        assert!(is_pure_builtin_decision_model("google/gemini-decision-2"));

        assert!(is_builtin_decision_model(
            &ProviderId::TypeSafe,
            "jev-1.16.0"
        ));
        assert!(is_builtin_decision_model(
            &ProviderId::TypeSafe,
            "jev-1.14.0"
        ));
        assert!(is_builtin_decision_model(
            &ProviderId::TypeSafe,
            "jev-latest"
        ));
        assert!(is_pure_builtin_decision_model("jev-1.16"));
        assert!(is_pure_builtin_decision_model("jev-1.14"));
        assert!(is_pure_builtin_decision_model("typesafe/jev-1.16"));
        assert!(is_pure_builtin_decision_model("typesafe/jev-1.14"));
        assert!(is_pure_builtin_decision_model("~typesafe/jev-latest"));

        assert!(is_builtin_decision_model(
            &ProviderId::CloudflareWorkersAi,
            "@cf/cloudflare/clef"
        ));
        assert!(is_builtin_decision_model(
            &ProviderId::CloudflareWorkersAi,
            "clef-2"
        ));
        assert!(is_pure_builtin_decision_model("clef-flash"));

        assert_eq!(
            default_decision_model_for_provider(&ProviderId::OpenAi),
            Some("gpt-6-luna")
        );
        assert_eq!(
            default_decision_model_for_provider(&ProviderId::Google),
            Some("gemini-decision-2")
        );
        assert_eq!(
            default_decision_model_for_provider(&ProviderId::TypeSafe),
            Some("jev-1.16.0")
        );
        assert_eq!(
            default_decision_model_for_provider(&ProviderId::OpenRouter),
            Some("typesafe/jev-1.16")
        );
        assert_eq!(
            default_decision_model_for_provider(&ProviderId::CloudflareWorkersAi),
            Some("clef")
        );
        assert_eq!(
            default_decision_model_for_provider(&ProviderId::Anthropic),
            None
        );
    }
}
