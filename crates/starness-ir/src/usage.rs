//! Canonical token usage, pricing, billing mode, and budget IR types.

use serde::{Deserialize, Serialize};

/// Built-in statechart event raised when a configured budget is exceeded and `on_exceeded == Event`.
pub const BUDGET_EXCEEDED_EVENT: &str = "starness.budget.exceeded";

/// Built-in statechart event raised once when usage crosses a configured `warn_at_ratio`.
pub const BUDGET_WARNING_EVENT: &str = "starness.budget.warning";

/// Action taken when a machine's configured budget cap is exceeded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetExceededAction {
    /// Abort execution with a `BudgetExceededError`.
    #[default]
    Fail,
    /// Enqueue [`BUDGET_EXCEEDED_EVENT`] so the statechart can transition gracefully.
    Event,
}

impl BudgetExceededAction {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fail" | "abort" | "error" => Some(Self::Fail),
            "event" | "emit" | "transition" => Some(Self::Event),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Event => "event",
        }
    }
}

/// Optional token and cost budget declared on a [`MachineDef`](crate::MachineDef) or supplied by the host/CLI.
///
/// Note: usage and cost reporting is always enabled even when `budget` is `None`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BudgetDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_at_ratio: Option<f64>,
    #[serde(default)]
    pub on_exceeded: BudgetExceededAction,
    /// When `true`, metered calls to models without known pricing fail immediately instead of warning.
    #[serde(default)]
    pub require_pricing: bool,
}

impl BudgetDef {
    /// Returns `true` if any numeric token or cost cap is configured.
    pub fn has_any_limit(&self) -> bool {
        self.max_tokens.is_some()
            || self.max_input_tokens.is_some()
            || self.max_output_tokens.is_some()
            || self.max_cost_usd.is_some()
    }

    /// Returns `true` if any limit or `require_pricing` enforcement is active.
    pub fn is_active(&self) -> bool {
        self.has_any_limit() || self.require_pricing
    }

    /// Merges another budget (e.g. CLI/host override) taking the stricter numeric bound on each cap.
    ///
    /// If `override_budget` has `on_exceeded == Fail` and introduces a cap (or `self` is `Fail`),
    /// `Fail` takes precedence so host guardrails cannot be weakened by a chart.
    pub fn merge_stricter(&self, override_budget: &Self) -> Self {
        let min_u64 = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (None, None) => None,
        };
        let min_f64 = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (None, None) => None,
        };

        let on_exceeded = if override_budget.has_any_limit()
            && override_budget.on_exceeded == BudgetExceededAction::Fail
        {
            BudgetExceededAction::Fail
        } else {
            self.on_exceeded
        };

        Self {
            max_tokens: min_u64(self.max_tokens, override_budget.max_tokens),
            max_input_tokens: min_u64(self.max_input_tokens, override_budget.max_input_tokens),
            max_output_tokens: min_u64(self.max_output_tokens, override_budget.max_output_tokens),
            max_cost_usd: min_f64(self.max_cost_usd, override_budget.max_cost_usd),
            warn_at_ratio: override_budget.warn_at_ratio.or(self.warn_at_ratio),
            on_exceeded,
            require_pricing: self.require_pricing || override_budget.require_pricing,
        }
    }

    /// Validates budget constraints, returning human-readable error reasons if invalid.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(v) = self.max_tokens
            && v == 0
        {
            return Err("budget `max_tokens` must be > 0".to_owned());
        }
        if let Some(v) = self.max_input_tokens
            && v == 0
        {
            return Err("budget `max_input_tokens` must be > 0".to_owned());
        }
        if let Some(v) = self.max_output_tokens
            && v == 0
        {
            return Err("budget `max_output_tokens` must be > 0".to_owned());
        }
        if let Some(v) = self.max_cost_usd
            && (!v.is_finite() || v <= 0.0)
        {
            return Err("budget `max_cost_usd` must be a finite number > 0.0".to_owned());
        }
        if let Some(r) = self.warn_at_ratio
            && (!r.is_finite() || r <= 0.0 || r >= 1.0)
        {
            return Err("budget `warn_at_ratio` must be strictly between 0.0 and 1.0".to_owned());
        }
        Ok(())
    }
}

/// Billing mode controlling how a model or agent's usage is attributed to metered USD spend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    /// Infer mode: `local` for localhost/Ollama endpoints, `api` for `@starness/llm` & `@starness/decide`,
    /// `subscription` for `@starness/acp` unless an API key env var is explicitly passed.
    #[default]
    Auto,
    /// Pay-per-token API billing: counts toward `metered_cost_usd` and `max_cost_usd`.
    Api,
    /// Flat-rate subscription (e.g. Claude Max, ChatGPT Plus): counts tokens and `equivalent_cost_usd`,
    /// does not count toward `metered_cost_usd` or `max_cost_usd`.
    Subscription,
    /// Self-hosted / local / free hardware: `$0.00` metered cost, never flagged as unpriced.
    Local,
}

impl BillingMode {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "api" | "metered" => Some(Self::Api),
            "subscription" | "sub" => Some(Self::Subscription),
            "local" | "free" | "byo" => Some(Self::Local),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Api => "api",
            Self::Subscription => "subscription",
            Self::Local => "local",
        }
    }
}

/// Per-million-token USD pricing rates for a model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_million: Option<f64>,
}

impl ModelPricing {
    /// Estimates USD cost for a normalized [`TokenUsage`] sample.
    ///
    /// Because [`TokenUsage::input_tokens`] is inclusive of cache reads and cache writes,
    /// non-cached input tokens are computed as `input_tokens.saturating_sub(cache_read + cache_write)`
    /// to avoid double-counting cached pools.
    pub fn estimate_cost(self, usage: &TokenUsage) -> UsageCost {
        let cache_read = usage.cache_read_tokens.unwrap_or(0);
        let cache_write = usage.cache_write_tokens.unwrap_or(0);
        let regular_input = usage
            .input_tokens
            .saturating_sub(cache_read.saturating_add(cache_write));
        let per_million = 1_000_000.0;

        #[allow(clippy::cast_precision_loss)]
        let input_usd = (regular_input as f64) * self.input_per_million / per_million;
        #[allow(clippy::cast_precision_loss)]
        let output_usd = (usage.output_tokens as f64) * self.output_per_million / per_million;
        #[allow(clippy::cast_precision_loss)]
        let cache_read_usd = (cache_read as f64)
            * self.cache_read_per_million.unwrap_or(self.input_per_million)
            / per_million;
        #[allow(clippy::cast_precision_loss)]
        let cache_write_usd = (cache_write as f64)
            * self
                .cache_write_per_million
                .unwrap_or(self.input_per_million)
            / per_million;

        UsageCost {
            input_usd,
            output_usd,
            cache_read_usd,
            cache_write_usd,
            total_usd: input_usd + output_usd + cache_read_usd + cache_write_usd,
        }
    }
}

/// Canonical token counts for one call or an aggregate of calls.
///
/// Invariant: `input_tokens` is **inclusive** of `cache_read_tokens` and `cache_write_tokens`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Total input tokens, including cache reads and cache writes.
    #[serde(default)]
    pub input_tokens: u64,
    /// Total output tokens (including reasoning tokens when billed as output).
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Total tokens (`>= input_tokens + output_tokens`).
    #[serde(default)]
    pub total_tokens: u64,
}

impl TokenUsage {
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.total_tokens == 0
            && self.cache_read_tokens.unwrap_or(0) == 0
            && self.cache_write_tokens.unwrap_or(0) == 0
            && self.reasoning_tokens.unwrap_or(0) == 0
    }

    /// Normalizes `input_tokens` and `total_tokens` to satisfy canonical invariants.
    pub fn normalized(mut self) -> Self {
        let cache_sum = self
            .cache_read_tokens
            .unwrap_or(0)
            .saturating_add(self.cache_write_tokens.unwrap_or(0));
        if self.input_tokens < cache_sum {
            self.input_tokens = cache_sum;
        }
        let sum = self.input_tokens.saturating_add(self.output_tokens);
        if self.total_tokens < sum {
            self.total_tokens = sum;
        }
        self
    }

    pub fn add_assign(&mut self, rhs: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(rhs.total_tokens);
        self.cache_read_tokens = add_opt_u64(self.cache_read_tokens, rhs.cache_read_tokens);
        self.cache_write_tokens = add_opt_u64(self.cache_write_tokens, rhs.cache_write_tokens);
        self.reasoning_tokens = add_opt_u64(self.reasoning_tokens, rhs.reasoning_tokens);
    }
}

fn add_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Estimated or reported USD cost of one call, split by token pool when known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageCost {
    pub input_usd: f64,
    pub output_usd: f64,
    pub cache_read_usd: f64,
    pub cache_write_usd: f64,
    pub total_usd: f64,
}

impl UsageCost {
    pub fn from_total(total_usd: f64) -> Self {
        Self {
            total_usd,
            ..Self::default()
        }
    }

    pub fn add_assign(&mut self, rhs: &Self) {
        self.input_usd += rhs.input_usd;
        self.output_usd += rhs.output_usd;
        self.cache_read_usd += rhs.cache_read_usd;
        self.cache_write_usd += rhs.cache_write_usd;
        self.total_usd += rhs.total_usd;
    }
}

/// Provenance of a call's cost calculation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    /// Reported directly by the provider / API response (e.g. OpenRouter, Claude CLI, ACP).
    ProviderReported,
    /// Computed from per-model `pricing = model_pricing(...)` override in `.star`.
    ModelOverride,
    /// Computed from user's `pricing.json` overrides file.
    UserOverride,
    /// Computed from the `models.dev` catalog (cached or vendored).
    Catalog,
    /// Explicitly `$0.00` because `billing == local`.
    LocalZero,
    /// No pricing information was available for this model.
    #[default]
    Unpriced,
}

/// Cumulative token and cost totals for a machine run or slice (state / model).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub tokens: TokenUsage,
    /// Metered API spend in USD (counts against `max_cost_usd` budgets).
    pub metered_cost_usd: f64,
    /// API-equivalent USD value of `subscription`-billed calls (informational only).
    pub equivalent_cost_usd: f64,
    /// Number of recorded LLM / decide / ACP calls.
    pub calls: u64,
    /// Metered calls with nonzero usage whose model had no known pricing.
    pub unpriced_calls: u64,
}

impl UsageTotals {
    pub fn is_fully_priced(&self) -> bool {
        self.unpriced_calls == 0
    }

    pub fn add_sample(
        &mut self,
        tokens: &TokenUsage,
        metered_cost_usd: Option<f64>,
        equivalent_cost_usd: Option<f64>,
        unpriced: bool,
    ) {
        self.calls = self.calls.saturating_add(1);
        self.tokens.add_assign(tokens);
        if let Some(c) = metered_cost_usd {
            self.metered_cost_usd += c;
        }
        if let Some(eq) = equivalent_cost_usd {
            self.equivalent_cost_usd += eq;
        }
        if unpriced && !tokens.is_zero() {
            self.unpriced_calls = self.unpriced_calls.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_cost_does_not_double_count_cached_tokens() {
        let pricing = ModelPricing {
            input_per_million: 3.0,
            output_per_million: 15.0,
            cache_read_per_million: Some(0.3),
            cache_write_per_million: Some(3.75),
        };
        let usage = TokenUsage {
            input_tokens: 1_000_000, // 500k regular + 400k cache read + 100k cache write
            output_tokens: 200_000,
            cache_read_tokens: Some(400_000),
            cache_write_tokens: Some(100_000),
            reasoning_tokens: None,
            total_tokens: 1_200_000,
        };
        let cost = pricing.estimate_cost(&usage);
        assert!((cost.input_usd - 1.5).abs() < 1e-9);
        assert!((cost.output_usd - 3.0).abs() < 1e-9);
        assert!((cost.cache_read_usd - 0.12).abs() < 1e-9);
        assert!((cost.cache_write_usd - 0.375).abs() < 1e-9);
        assert!((cost.total_usd - 4.995).abs() < 1e-9);
    }

    #[test]
    fn budget_merge_takes_stricter_bounds() {
        let chart = BudgetDef {
            max_tokens: Some(100_000),
            max_cost_usd: Some(2.0),
            on_exceeded: BudgetExceededAction::Event,
            require_pricing: false,
            ..BudgetDef::default()
        };
        let cli = BudgetDef {
            max_tokens: Some(50_000),
            max_cost_usd: Some(5.0),
            on_exceeded: BudgetExceededAction::Fail,
            require_pricing: true,
            ..BudgetDef::default()
        };
        let merged = chart.merge_stricter(&cli);
        assert_eq!(merged.max_tokens, Some(50_000));
        assert_eq!(merged.max_cost_usd, Some(2.0));
        assert_eq!(merged.on_exceeded, BudgetExceededAction::Fail);
        assert!(merged.require_pricing);
    }

    #[test]
    fn budget_validation_rejects_invalid_values() {
        assert!(BudgetDef {
            max_tokens: Some(0),
            ..BudgetDef::default()
        }
        .validate()
        .is_err());
        assert!(BudgetDef {
            max_cost_usd: Some(-1.0),
            ..BudgetDef::default()
        }
        .validate()
        .is_err());
        assert!(BudgetDef {
            warn_at_ratio: Some(1.0),
            ..BudgetDef::default()
        }
        .validate()
        .is_err());
        assert!(BudgetDef {
            max_cost_usd: Some(1.5),
            warn_at_ratio: Some(0.8),
            ..BudgetDef::default()
        }
        .validate()
        .is_ok());
    }
}
