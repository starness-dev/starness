//! Run-level token/cost usage tracking, subchart rollup, and optional budget enforcement.
//!
//! Reporting is always enabled on every run; budget enforcement is strictly opt-in and only
//! triggers when a chart's `budget(...)` or a CLI/host override sets limits or `require_pricing`.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use starness_ir::{
    BillingMode, BudgetDef, BudgetExceededAction, CostSource, TokenUsage, UsageTotals,
};

/// One normalized usage sample reported by a driver (`@starness/llm`, `@starness/decide`, `@starness/acp`, or custom).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSample {
    pub provider: String,
    pub model: String,
    pub billing: BillingMode,
    pub tokens: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metered_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equivalent_cost_usd: Option<f64>,
    pub cost_source: CostSource,
}

/// Attributed usage record for one completed service call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub invoke_id: String,
    pub state: String,
    pub src: String,
    pub provider: String,
    pub model: String,
    pub billing: BillingMode,
    pub tokens: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metered_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equivalent_cost_usd: Option<f64>,
    pub cost_source: CostSource,
}

/// Complete usage and cost report for a statechart run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    pub totals: UsageTotals,
    pub by_state: BTreeMap<String, UsageTotals>,
    pub by_model: BTreeMap<String, UsageTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetDef>,
    #[serde(default)]
    pub budget_exceeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_exceeded_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<UsageRecord>,
}

/// Details of a budget threshold warning or violation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetViolation {
    pub metric: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    pub actual: f64,
    pub message: String,
}

/// Enforcement decision returned after recording one usage sample.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetCheckOutcome {
    Ok,
    Warning(BudgetViolation),
    ExceededEvent(BudgetViolation),
    ExceededFail(BudgetViolation),
}

struct TrackerInner {
    budget: Option<BudgetDef>,
    totals: UsageTotals,
    by_state: BTreeMap<String, UsageTotals>,
    by_model: BTreeMap<String, UsageTotals>,
    calls: Vec<UsageRecord>,
    warning_emitted: bool,
    exceeded: Option<BudgetViolation>,
    exceeded_event_emitted: bool,
    warned_unpriced_models: HashSet<String>,
}

/// Thread-safe accumulator of token/cost usage and optional budget state for one machine run.
pub struct UsageTracker {
    inner: Mutex<TrackerInner>,
    parent: Option<Arc<UsageTracker>>,
}

impl std::fmt::Debug for UsageTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsageTracker")
            .field("totals", &self.totals())
            .finish_non_exhaustive()
    }
}

impl UsageTracker {
    /// Creates a new tracker with an optional effective [`BudgetDef`].
    pub fn new(budget: Option<BudgetDef>) -> Self {
        Self::with_parent(budget, None)
    }

    /// Creates a child tracker that also rolls up every recorded sample into `parent`.
    pub fn with_parent(budget: Option<BudgetDef>, parent: Option<Arc<UsageTracker>>) -> Self {
        Self {
            inner: Mutex::new(TrackerInner {
                budget,
                totals: UsageTotals::default(),
                by_state: BTreeMap::new(),
                by_model: BTreeMap::new(),
                calls: Vec::new(),
                warning_emitted: false,
                exceeded: None,
                exceeded_event_emitted: false,
                warned_unpriced_models: HashSet::new(),
            }),
            parent,
        }
    }

    /// Merges a stricter host/CLI budget override into this tracker.
    pub fn apply_budget_override(&self, override_budget: &BudgetDef) {
        if !override_budget.is_active() {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.budget = Some(match &guard.budget {
            Some(existing) => existing.merge_stricter(override_budget),
            None => override_budget.clone(),
        });
    }

    /// Returns the effective budget, if any.
    pub fn budget(&self) -> Option<BudgetDef> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .budget
            .clone()
    }

    /// Returns a snapshot of the cumulative totals so far.
    pub fn totals(&self) -> UsageTotals {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .totals
            .clone()
    }

    /// Returns the full usage report (totals, breakdowns, calls, budget status).
    pub fn report(&self) -> UsageReport {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        UsageReport {
            totals: guard.totals.clone(),
            by_state: guard.by_state.clone(),
            by_model: guard.by_model.clone(),
            budget: guard.budget.clone(),
            budget_exceeded: guard.exceeded.is_some(),
            budget_exceeded_reason: guard.exceeded.as_ref().map(|v| v.message.clone()),
            calls: guard.calls.clone(),
        }
    }

    /// Pre-call gate called before executing an `llm`, `decide`, or `acp` service.
    ///
    /// Only blocks when a hard (`on_exceeded == Fail`) budget has already been exceeded.
    /// When no budget is set (reporting-only mode) or `on_exceeded == Event`, always returns `Ok(())`.
    pub fn check_before_invoke(&self) -> anyhow::Result<()> {
        if let Some(parent) = &self.parent {
            parent.check_before_invoke()?;
        }
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(violation) = &guard.exceeded
            && guard
                .budget
                .as_ref()
                .is_none_or(|b| b.on_exceeded == BudgetExceededAction::Fail)
        {
            anyhow::bail!("{}", violation.message);
        }
        Ok(())
    }

    /// Checks whether an in-flight incremental usage update (e.g. ACP `usage_update`) would
    /// exceed a hard (`on_exceeded == Fail`) budget cap.
    pub fn check_streaming_cap(
        &self,
        incremental_tokens: u64,
        incremental_metered_usd: f64,
    ) -> Option<BudgetViolation> {
        if let Some(parent) = &self.parent
            && let Some(v) =
                parent.check_streaming_cap(incremental_tokens, incremental_metered_usd)
        {
            return Some(v);
        }
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let budget = guard.budget.as_ref()?;
        if budget.on_exceeded != BudgetExceededAction::Fail {
            return None;
        }
        let projected_tokens = guard.totals.tokens.total_tokens.saturating_add(incremental_tokens);
        let projected_cost = guard.totals.metered_cost_usd + incremental_metered_usd;
        if let Some(max_tok) = budget.max_tokens
            && projected_tokens > max_tok
        {
            #[allow(clippy::cast_precision_loss)]
            return Some(BudgetViolation {
                metric: "max_tokens".to_owned(),
                limit: Some(max_tok as f64),
                actual: projected_tokens as f64,
                message: format!(
                    "budget exceeded: total tokens ({projected_tokens}) exceeded max_tokens ({max_tok})"
                ),
            });
        }
        if let Some(max_usd) = budget.max_cost_usd
            && projected_cost > max_usd
        {
            return Some(BudgetViolation {
                metric: "max_cost_usd".to_owned(),
                limit: Some(max_usd),
                actual: projected_cost,
                message: format!(
                    "budget exceeded: metered cost (${projected_cost:.4}) exceeded max_cost_usd (${max_usd:.4})"
                ),
            });
        }
        None
    }

    /// Records a completed service call's usage, rolls it up to any parent tracker,
    /// Records one completed call's usage on this tracker and its ancestors (if any),
    /// and returns `(updated_totals, outcome, should_warn_unpriced)`.
    pub fn record(
        &self,
        invoke_id: &str,
        state: &str,
        src: &str,
        sample: UsageSample,
    ) -> (UsageTotals, BudgetCheckOutcome, Option<String>) {
        let parent_fail = self.parent.as_ref().and_then(|parent| {
            let (_, parent_outcome, _) = parent.record(invoke_id, state, src, sample.clone());
            match parent_outcome {
                BudgetCheckOutcome::ExceededFail(v) => Some(BudgetCheckOutcome::ExceededFail(v)),
                _ => None,
            }
        });
        let (totals, local_outcome, unpriced_warning) =
            self.record_local(invoke_id, state, src, sample);
        let effective_outcome = match (local_outcome, parent_fail) {
            (BudgetCheckOutcome::ExceededFail(v), _) => BudgetCheckOutcome::ExceededFail(v),
            (_, Some(fail)) => fail,
            (other, None) => other,
        };
        (totals, effective_outcome, unpriced_warning)
    }

    /// Records one completed call's usage on this tracker only (without recursing to `parent`).
    /// Used by `TraceHub` when walking the hub ancestor chain so each level fires its own
    /// budget warning/exceeded event sink.
    pub fn record_local(
        &self,
        invoke_id: &str,
        state: &str,
        src: &str,
        sample: UsageSample,
    ) -> (UsageTotals, BudgetCheckOutcome, Option<String>) {

        let unpriced = sample.billing == BillingMode::Api
            && sample.cost_source == CostSource::Unpriced
            && !sample.tokens.is_zero();

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        guard.totals.add_sample(
            &sample.tokens,
            sample.metered_cost_usd,
            sample.equivalent_cost_usd,
            unpriced,
        );
        guard
            .by_state
            .entry(state.to_owned())
            .or_default()
            .add_sample(
                &sample.tokens,
                sample.metered_cost_usd,
                sample.equivalent_cost_usd,
                unpriced,
            );
        let model_key = if sample.provider.is_empty() {
            sample.model.clone()
        } else {
            format!("{}:{}", sample.provider, sample.model)
        };
        guard.by_model.entry(model_key.clone()).or_default().add_sample(
            &sample.tokens,
            sample.metered_cost_usd,
            sample.equivalent_cost_usd,
            unpriced,
        );

        guard.calls.push(UsageRecord {
            invoke_id: invoke_id.to_owned(),
            state: state.to_owned(),
            src: src.to_owned(),
            provider: sample.provider.clone(),
            model: sample.model.clone(),
            billing: sample.billing,
            tokens: sample.tokens,
            metered_cost_usd: sample.metered_cost_usd,
            equivalent_cost_usd: sample.equivalent_cost_usd,
            cost_source: sample.cost_source,
        });

        let mut unpriced_warning: Option<String> = None;
        if unpriced && guard.warned_unpriced_models.insert(model_key.clone()) {
            unpriced_warning = Some(format!(
                "no pricing found for `{model_key}` (tokens counted; set `billing = \"local\"` or `pricing = model_pricing(...)` to silence)"
            ));
        }

        let outcome = evaluate_budget(&mut guard, &model_key, unpriced);
        (guard.totals.clone(), outcome, unpriced_warning)
    }
}

fn evaluate_budget(
    inner: &mut TrackerInner,
    model_key: &str,
    just_hit_unpriced: bool,
) -> BudgetCheckOutcome {
    let Some(budget) = inner.budget.clone() else {
        return BudgetCheckOutcome::Ok;
    };
    if !budget.is_active() {
        return BudgetCheckOutcome::Ok;
    }

    // 1. `--require-pricing` / `require_pricing = True` check.
    if just_hit_unpriced && budget.require_pricing {
        let violation = BudgetViolation {
            metric: "require_pricing".to_owned(),
            limit: None,
            actual: inner.totals.unpriced_calls as f64,
            message: format!(
                "pricing required: no pricing data for metered model `{model_key}` (pass `pricing = model_pricing(...)`, set `billing = \"local\"`, or add it to pricing.json)"
            ),
        };
        inner.exceeded = Some(violation.clone());
        return BudgetCheckOutcome::ExceededFail(violation);
    }

    // 2. Hard/event cap checks.
    if let Some(violation) = check_cap_violation(&budget, &inner.totals) {
        inner.exceeded = Some(violation.clone());
        return match budget.on_exceeded {
            BudgetExceededAction::Fail => BudgetCheckOutcome::ExceededFail(violation),
            BudgetExceededAction::Event => {
                if inner.exceeded_event_emitted {
                    BudgetCheckOutcome::Ok
                } else {
                    inner.exceeded_event_emitted = true;
                    BudgetCheckOutcome::ExceededEvent(violation)
                }
            }
        };
    }

    // 3. Soft warning ratio check (emitted at most once).
    if !inner.warning_emitted
        && let Some(ratio) = budget.warn_at_ratio
        && let Some(warn) = check_warning_ratio(&budget, &inner.totals, ratio)
    {
        inner.warning_emitted = true;
        return BudgetCheckOutcome::Warning(warn);
    }

    BudgetCheckOutcome::Ok
}

fn check_cap_violation(budget: &BudgetDef, totals: &UsageTotals) -> Option<BudgetViolation> {
    if let Some(max_tok) = budget.max_tokens
        && totals.tokens.total_tokens > max_tok
    {
        #[allow(clippy::cast_precision_loss)]
        return Some(BudgetViolation {
            metric: "max_tokens".to_owned(),
            limit: Some(max_tok as f64),
            actual: totals.tokens.total_tokens as f64,
            message: format!(
                "budget exceeded: total tokens ({}) exceeded max_tokens ({max_tok})",
                totals.tokens.total_tokens
            ),
        });
    }
    if let Some(max_in) = budget.max_input_tokens
        && totals.tokens.input_tokens > max_in
    {
        #[allow(clippy::cast_precision_loss)]
        return Some(BudgetViolation {
            metric: "max_input_tokens".to_owned(),
            limit: Some(max_in as f64),
            actual: totals.tokens.input_tokens as f64,
            message: format!(
                "budget exceeded: input tokens ({}) exceeded max_input_tokens ({max_in})",
                totals.tokens.input_tokens
            ),
        });
    }
    if let Some(max_out) = budget.max_output_tokens
        && totals.tokens.output_tokens > max_out
    {
        #[allow(clippy::cast_precision_loss)]
        return Some(BudgetViolation {
            metric: "max_output_tokens".to_owned(),
            limit: Some(max_out as f64),
            actual: totals.tokens.output_tokens as f64,
            message: format!(
                "budget exceeded: output tokens ({}) exceeded max_output_tokens ({max_out})",
                totals.tokens.output_tokens
            ),
        });
    }
    if let Some(max_usd) = budget.max_cost_usd
        && totals.metered_cost_usd > max_usd
    {
        return Some(BudgetViolation {
            metric: "max_cost_usd".to_owned(),
            limit: Some(max_usd),
            actual: totals.metered_cost_usd,
            message: format!(
                "budget exceeded: metered cost (${:.4}) exceeded max_cost_usd (${max_usd:.4})",
                totals.metered_cost_usd
            ),
        });
    }
    None
}

fn check_warning_ratio(
    budget: &BudgetDef,
    totals: &UsageTotals,
    ratio: f64,
) -> Option<BudgetViolation> {
    if let Some(max_usd) = budget.max_cost_usd
        && totals.metered_cost_usd >= max_usd * ratio
    {
        return Some(BudgetViolation {
            metric: "max_cost_usd".to_owned(),
            limit: Some(max_usd),
            actual: totals.metered_cost_usd,
            message: format!(
                "budget warning: metered cost (${:.4}) reached {:.0}% of max_cost_usd (${max_usd:.4})",
                totals.metered_cost_usd,
                ratio * 100.0
            ),
        });
    }
    if let Some(max_tok) = budget.max_tokens {
        #[allow(clippy::cast_precision_loss)]
        let actual = totals.tokens.total_tokens as f64;
        #[allow(clippy::cast_precision_loss)]
        let limit = max_tok as f64;
        if actual >= limit * ratio {
            return Some(BudgetViolation {
                metric: "max_tokens".to_owned(),
                limit: Some(limit),
                actual,
                message: format!(
                    "budget warning: total tokens ({}) reached {:.0}% of max_tokens ({max_tok})",
                    totals.tokens.total_tokens,
                    ratio * 100.0
                ),
            });
        }
    }
    None
}

/// Formats a compact, human-readable end-of-run usage summary for CLI output.
pub fn format_usage_summary(report: &UsageReport) -> String {
    let t = &report.totals;
    if t.calls == 0 {
        return String::new();
    }
    let mut lines = Vec::new();
    let mut token_parts = vec![
        format!("in={}", format_count(t.tokens.input_tokens)),
        format!("out={}", format_count(t.tokens.output_tokens)),
    ];
    if let Some(cr) = t.tokens.cache_read_tokens
        && cr > 0
    {
        token_parts.push(format!("cache_read={}", format_count(cr)));
    }
    if let Some(cw) = t.tokens.cache_write_tokens
        && cw > 0
    {
        token_parts.push(format!("cache_write={}", format_count(cw)));
    }
    if let Some(r) = t.tokens.reasoning_tokens
        && r > 0
    {
        token_parts.push(format!("reasoning={}", format_count(r)));
    }

    let mut cost_parts = Vec::new();
    let metered_str = if t.unpriced_calls > 0 {
        format!(
            "{}* ({} unpriced)",
            format_usd(t.metered_cost_usd),
            t.unpriced_calls
        )
    } else {
        format_usd(t.metered_cost_usd)
    };
    if let Some(max_usd) = report.budget.as_ref().and_then(|b| b.max_cost_usd) {
        cost_parts.push(format!("cost={metered_str} / {}", format_usd(max_usd)));
    } else {
        cost_parts.push(format!("cost={metered_str}"));
    }
    if t.equivalent_cost_usd > 0.0 {
        cost_parts.push(format!("sub_equiv={}", format_usd(t.equivalent_cost_usd)));
    }

    lines.push(format!(
        "Usage ({} call{}): {} total tokens ({}) | {}",
        t.calls,
        if t.calls == 1 { "" } else { "s" },
        format_count(t.tokens.total_tokens),
        token_parts.join(", "),
        cost_parts.join(" | "),
    ));

    // Always break down by driver kind (`llm` / `decide` / `acp` / custom), provider:model, and billing.
    let mut by_source: BTreeMap<(String, String, BillingMode), UsageTotals> = BTreeMap::new();
    for call in &report.calls {
        let kind = driver_display_label(&call.src);
        let model_key = if call.provider.is_empty() {
            call.model.clone()
        } else {
            format!("{}:{}", call.provider, call.model)
        };
        let unpriced = call.billing == BillingMode::Api
            && call.cost_source == CostSource::Unpriced
            && !call.tokens.is_zero();
        by_source
            .entry((kind, model_key, call.billing))
            .or_default()
            .add_sample(
                &call.tokens,
                call.metered_cost_usd,
                call.equivalent_cost_usd,
                unpriced,
            );
    }

    if !by_source.is_empty() {
        for ((kind, model_key, billing), s_tot) in &by_source {
            let mut sub_tokens = vec![
                format!("in={}", format_count(s_tot.tokens.input_tokens)),
                format!("out={}", format_count(s_tot.tokens.output_tokens)),
            ];
            if let Some(cr) = s_tot.tokens.cache_read_tokens
                && cr > 0
            {
                sub_tokens.push(format!("cache_read={}", format_count(cr)));
            }
            if let Some(cw) = s_tot.tokens.cache_write_tokens
                && cw > 0
            {
                sub_tokens.push(format!("cache_write={}", format_count(cw)));
            }
            if let Some(r) = s_tot.tokens.reasoning_tokens
                && r > 0
            {
                sub_tokens.push(format!("reasoning={}", format_count(r)));
            }

            let billing_tag = match billing {
                BillingMode::Subscription => ", subscription",
                BillingMode::Local => ", local",
                _ => "",
            };
            let cost_str = if s_tot.unpriced_calls > 0 {
                format!(
                    "{}* ({} unpriced)",
                    format_usd(s_tot.metered_cost_usd),
                    s_tot.unpriced_calls
                )
            } else if *billing == BillingMode::Subscription && s_tot.equivalent_cost_usd > 0.0 {
                format!(
                    "{} (sub_equiv {})",
                    format_usd(s_tot.metered_cost_usd),
                    format_usd(s_tot.equivalent_cost_usd)
                )
            } else {
                format_usd(s_tot.metered_cost_usd)
            };

            lines.push(format!(
                "  [{kind}] {model_key} ({} call{}{billing_tag}): {} tok ({}) | {cost_str}",
                s_tot.calls,
                if s_tot.calls == 1 { "" } else { "s" },
                format_count(s_tot.tokens.total_tokens),
                sub_tokens.join(", "),
            ));
        }
    } else if !report.by_model.is_empty() {
        for (model, m_tot) in &report.by_model {
            lines.push(format!(
                "  model {model}: {} tok, {}{}",
                format_count(m_tot.tokens.total_tokens),
                format_usd(m_tot.metered_cost_usd),
                if m_tot.equivalent_cost_usd > 0.0 {
                    format!(" (sub_equiv {})", format_usd(m_tot.equivalent_cost_usd))
                } else {
                    String::new()
                }
            ));
        }
    }
    if report.by_state.len() > 1 {
        for (state, s_tot) in &report.by_state {
            lines.push(format!(
                "  state {state}: {} tok, {}",
                format_count(s_tot.tokens.total_tokens),
                format_usd(s_tot.metered_cost_usd),
            ));
        }
    }
    lines.join("\n")
}

fn driver_display_label(src: &str) -> String {
    match src {
        "__starness_builtin_llm__" => "llm".to_owned(),
        "__starness_builtin_decide__" => "decide".to_owned(),
        "__starness_builtin_acp__" => "acp".to_owned(),
        "__starness_builtin_mcp__" => "mcp".to_owned(),
        "" => "service".to_owned(),
        other => other.to_owned(),
    }
}

/// Formats a USD amount cleanly, showing 6 decimals for nonzero micro-costs (`< $0.0001`).
pub fn format_usd(amount: f64) -> String {
    if amount > 0.0 && amount < 0.0001 {
        format!("${amount:.6}")
    } else {
        format!("${amount:.4}")
    }
}

/// Formats a compact token count (e.g. `12400` -> `12.4k`, `1500000` -> `1.50M`).
pub fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        #[allow(clippy::cast_precision_loss)]
        return format!("{:.2}M", (n as f64) / 1_000_000.0);
    }
    if n >= 1_000 {
        #[allow(clippy::cast_precision_loss)]
        return format!("{:.1}k", (n as f64) / 1_000.0);
    }
    n.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reporting_only_mode_never_fails_even_with_unpriced_calls() {
        let tracker = UsageTracker::new(None);
        let (totals, outcome, warn) = tracker.record(
            "call_1",
            "drafting",
            "__starness_builtin_llm__",
            UsageSample {
                provider: "custom".into(),
                model: "mystery-7b".into(),
                billing: BillingMode::Api,
                tokens: TokenUsage {
                    input_tokens: 1000,
                    output_tokens: 500,
                    total_tokens: 1500,
                    ..TokenUsage::default()
                },
                metered_cost_usd: None,
                equivalent_cost_usd: None,
                cost_source: CostSource::Unpriced,
            },
        );
        assert_eq!(outcome, BudgetCheckOutcome::Ok);
        assert!(warn.is_some());
        assert_eq!(totals.unpriced_calls, 1);
        assert!(tracker.check_before_invoke().is_ok());
    }

    #[test]
    fn require_pricing_fails_on_unpriced_metered_call() {
        let tracker = UsageTracker::new(Some(BudgetDef {
            require_pricing: true,
            ..BudgetDef::default()
        }));
        let (_, outcome, _) = tracker.record(
            "call_1",
            "drafting",
            "__starness_builtin_llm__",
            UsageSample {
                provider: "custom".into(),
                model: "mystery-7b".into(),
                billing: BillingMode::Api,
                tokens: TokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    total_tokens: 150,
                    ..TokenUsage::default()
                },
                metered_cost_usd: None,
                equivalent_cost_usd: None,
                cost_source: CostSource::Unpriced,
            },
        );
        assert!(matches!(outcome, BudgetCheckOutcome::ExceededFail(_)));
        assert!(tracker.check_before_invoke().is_err());
    }

    #[test]
    fn subscription_calls_do_not_trip_max_cost_usd_but_trip_max_tokens() {
        let tracker = UsageTracker::new(Some(BudgetDef {
            max_cost_usd: Some(0.10),
            max_tokens: Some(1000),
            ..BudgetDef::default()
        }));
        let (t1, o1, _) = tracker.record(
            "acp_1",
            "coding",
            "__starness_builtin_acp__",
            UsageSample {
                provider: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                billing: BillingMode::Subscription,
                tokens: TokenUsage {
                    input_tokens: 600,
                    output_tokens: 200,
                    total_tokens: 800,
                    ..TokenUsage::default()
                },
                metered_cost_usd: Some(0.0),
                equivalent_cost_usd: Some(0.50),
                cost_source: CostSource::ProviderReported,
            },
        );
        assert_eq!(o1, BudgetCheckOutcome::Ok);
        assert!((t1.metered_cost_usd - 0.0).abs() < 1e-9);
        assert!((t1.equivalent_cost_usd - 0.50).abs() < 1e-9);

        let (_, o2, _) = tracker.record(
            "acp_2",
            "coding",
            "__starness_builtin_acp__",
            UsageSample {
                provider: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                billing: BillingMode::Subscription,
                tokens: TokenUsage {
                    input_tokens: 200,
                    output_tokens: 100,
                    total_tokens: 300,
                    ..TokenUsage::default()
                },
                metered_cost_usd: Some(0.0),
                equivalent_cost_usd: Some(0.20),
                cost_source: CostSource::ProviderReported,
            },
        );
        assert!(matches!(o2, BudgetCheckOutcome::ExceededFail(v) if v.metric == "max_tokens"));
    }
}
