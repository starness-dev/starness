//! Run-level token/cost usage tracking, subchart rollup, and optional budget enforcement.
//!
//! Reporting is always enabled on every run; budget enforcement is strictly opt-in and only
//! triggers when a chart's `budget(...)` or a CLI/host override sets limits or `require_pricing`.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use starness_ir::{
    BUDGET_EXCEEDED_EVENT, BUDGET_WARNING_EVENT, BudgetDef, BudgetExceededAction, BudgetOverride,
    BuiltinService, CostSource, ResolvedBilling, TokenUsage, UsageTotals,
};

use crate::trace::BudgetEventSink;

/// One normalized usage sample reported by a driver (`@starness/llm`, `@starness/decide`, `@starness/acp`, or custom).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSample {
    pub provider: String,
    pub model: String,
    pub billing: ResolvedBilling,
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
    pub billing: ResolvedBilling,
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

/// Persisted snapshot of a [`UsageTracker`], stored in SQLite without `#[serde(flatten)]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub report: UsageReport,
    #[serde(default)]
    pub warned: bool,
    #[serde(default)]
    pub exceeded_event_emitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exceeded: Option<BudgetViolation>,
}

/// Typed budget threshold or pricing violation preserving exact `u64` token precision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetViolationKind {
    MaxTokens { used: u64, limit: u64 },
    MaxInputTokens { used: u64, limit: u64 },
    MaxOutputTokens { used: u64, limit: u64 },
    MaxCostUsd { used: f64, limit: f64 },
    UnpricedModel { model: String },
}

impl BudgetViolationKind {
    pub fn metric(&self) -> &'static str {
        match self {
            Self::MaxTokens { .. } => "max_tokens",
            Self::MaxInputTokens { .. } => "max_input_tokens",
            Self::MaxOutputTokens { .. } => "max_output_tokens",
            Self::MaxCostUsd { .. } => "max_cost_usd",
            Self::UnpricedModel { .. } => "require_pricing",
        }
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn limit_f64(&self) -> Option<f64> {
        match self {
            Self::MaxTokens { limit, .. }
            | Self::MaxInputTokens { limit, .. }
            | Self::MaxOutputTokens { limit, .. } => Some(*limit as f64),
            Self::MaxCostUsd { limit, .. } => Some(*limit),
            Self::UnpricedModel { .. } => None,
        }
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn actual_f64(&self, unpriced_calls: u64) -> f64 {
        match self {
            Self::MaxTokens { used, .. }
            | Self::MaxInputTokens { used, .. }
            | Self::MaxOutputTokens { used, .. } => *used as f64,
            Self::MaxCostUsd { used, .. } => *used,
            Self::UnpricedModel { .. } => unpriced_calls as f64,
        }
    }

    pub fn is_unpriced(&self) -> bool {
        matches!(self, Self::UnpricedModel { .. })
    }
}

/// Details of a budget threshold warning or violation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetViolation {
    pub metric: String,
    pub kind: BudgetViolationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    pub actual: f64,
    pub message: String,
}

impl BudgetViolation {
    pub fn exceeded(kind: BudgetViolationKind, unpriced_calls: u64) -> Self {
        let message = match &kind {
            BudgetViolationKind::MaxTokens { used, limit } => {
                format!("budget exceeded: total tokens ({used}) exceeded max_tokens ({limit})")
            }
            BudgetViolationKind::MaxInputTokens { used, limit } => {
                format!(
                    "budget exceeded: input tokens ({used}) exceeded max_input_tokens ({limit})"
                )
            }
            BudgetViolationKind::MaxOutputTokens { used, limit } => {
                format!(
                    "budget exceeded: output tokens ({used}) exceeded max_output_tokens ({limit})"
                )
            }
            BudgetViolationKind::MaxCostUsd { used, limit } => {
                format!(
                    "budget exceeded: metered cost (${used:.4}) exceeded max_cost_usd (${limit:.4})"
                )
            }
            BudgetViolationKind::UnpricedModel { model } => {
                format!(
                    "pricing required: no pricing data for metered model `{model}` (pass `pricing = model_pricing(...)`, set `billing = \"local\"`, or add it to pricing.json)"
                )
            }
        };
        Self {
            metric: kind.metric().to_owned(),
            limit: kind.limit_f64(),
            actual: kind.actual_f64(unpriced_calls),
            kind,
            message,
        }
    }

    pub fn warning(kind: BudgetViolationKind, ratio: f64) -> Self {
        let pct = ratio * 100.0;
        let message = match &kind {
            BudgetViolationKind::MaxCostUsd { used, limit } => {
                format!(
                    "budget warning: metered cost (${used:.4}) reached {pct:.0}% of max_cost_usd (${limit:.4})"
                )
            }
            BudgetViolationKind::MaxTokens { used, limit } => {
                format!(
                    "budget warning: total tokens ({used}) reached {pct:.0}% of max_tokens ({limit})"
                )
            }
            BudgetViolationKind::MaxInputTokens { used, limit } => {
                format!(
                    "budget warning: input tokens ({used}) reached {pct:.0}% of max_input_tokens ({limit})"
                )
            }
            BudgetViolationKind::MaxOutputTokens { used, limit } => {
                format!(
                    "budget warning: output tokens ({used}) reached {pct:.0}% of max_output_tokens ({limit})"
                )
            }
            BudgetViolationKind::UnpricedModel { model } => {
                format!("pricing warning: no pricing data for metered model `{model}`")
            }
        };
        Self {
            metric: kind.metric().to_owned(),
            limit: kind.limit_f64(),
            actual: kind.actual_f64(0),
            kind,
            message,
        }
    }
}

/// Enforcement decision returned after recording one usage sample.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetCheckOutcome {
    Ok,
    Warning(BudgetViolation),
    ExceededEvent(BudgetViolation),
    ExceededFail(BudgetViolation),
}

struct PendingBudgetNotice {
    sink: Option<BudgetEventSink>,
    event_type: &'static str,
    payload: serde_json::Value,
    message: String,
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
    scope_prefix: Option<String>,
    budget_event_sink: Option<BudgetEventSink>,
}

impl std::fmt::Debug for UsageTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsageTracker")
            .field("totals", &self.totals())
            .field("scope_prefix", &self.scope_prefix)
            .finish_non_exhaustive()
    }
}

impl UsageTracker {
    /// Creates a new tracker with an optional effective [`BudgetDef`].
    pub fn new(budget: Option<BudgetDef>) -> Self {
        Self::with_parent_and_scope(budget, None, None, None)
    }

    /// Creates a child tracker that also rolls up every recorded sample into `parent`.
    pub fn with_parent(budget: Option<BudgetDef>, parent: Option<Arc<UsageTracker>>) -> Self {
        Self::with_parent_and_scope(budget, parent, None, None)
    }

    /// Creates a tracker wired with an optional `parent`, qualified `scope_prefix` for parent
    /// `by_state` attribution, and `budget_event_sink` for raising chart budget events.
    pub fn with_parent_and_scope(
        budget: Option<BudgetDef>,
        parent: Option<Arc<UsageTracker>>,
        scope_prefix: Option<String>,
        budget_event_sink: Option<BudgetEventSink>,
    ) -> Self {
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
            scope_prefix,
            budget_event_sink,
        }
    }

    /// Reconstructs a tracker from a persisted [`UsageSnapshot`].
    pub fn from_snapshot(snapshot: UsageSnapshot) -> Self {
        let tracker = Self::new(None);
        tracker.hydrate_from_snapshot(snapshot);
        tracker
    }

    /// Restores cumulative totals, breakdowns, calls, warning flag, and exceeded state.
    pub fn hydrate_from_snapshot(&self, snapshot: UsageSnapshot) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.warned_unpriced_models.clear();
        for call in &snapshot.report.calls {
            if call.billing == ResolvedBilling::Api
                && call.cost_source == CostSource::Unpriced
                && !call.tokens.is_zero()
            {
                let key = format_model_key(&call.provider, &call.model);
                guard.warned_unpriced_models.insert(key);
            }
        }
        guard.totals = snapshot.report.totals;
        guard.by_state = snapshot.report.by_state;
        guard.by_model = snapshot.report.by_model;
        if guard.budget.is_none() {
            guard.budget = snapshot.report.budget;
        }
        guard.calls = snapshot.report.calls;
        guard.warning_emitted = snapshot.warned;
        guard.exceeded_event_emitted = snapshot.exceeded_event_emitted;
        guard.exceeded = snapshot.exceeded;
    }

    /// Sets this tracker's base [`BudgetDef`] (or merges strictly if one is already set).
    pub fn apply_budget(&self, budget: &BudgetDef) {
        if !budget.is_active() {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.budget = Some(match &guard.budget {
            Some(existing) => {
                let ov = BudgetOverride {
                    max_tokens: budget.max_tokens,
                    max_input_tokens: budget.max_input_tokens,
                    max_output_tokens: budget.max_output_tokens,
                    max_cost_usd: budget.max_cost_usd,
                    warn_at_ratio: budget.warn_at_ratio,
                    on_exceeded: if budget.on_exceeded == BudgetExceededAction::Fail {
                        Some(BudgetExceededAction::Fail)
                    } else {
                        None
                    },
                    require_pricing: if budget.require_pricing {
                        Some(true)
                    } else {
                        None
                    },
                };
                existing.apply_override(&ov)
            }
            None => budget.clone(),
        });
    }

    /// Applies a partial host/CLI [`BudgetOverride`] onto this tracker.
    pub fn apply_budget_override(&self, ov: &BudgetOverride) {
        if ov.is_empty() {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.budget = Some(match &guard.budget {
            Some(existing) => existing.apply_override(ov),
            None => ov.to_budget_def(),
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

    /// Captures a persistable [`UsageSnapshot`] (report plus warning/exceeded state).
    pub fn snapshot(&self) -> UsageSnapshot {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        UsageSnapshot {
            report: UsageReport {
                totals: guard.totals.clone(),
                by_state: guard.by_state.clone(),
                by_model: guard.by_model.clone(),
                budget: guard.budget.clone(),
                budget_exceeded: guard.exceeded.is_some(),
                budget_exceeded_reason: guard.exceeded.as_ref().map(|v| v.message.clone()),
                calls: guard.calls.clone(),
            },
            warned: guard.warning_emitted,
            exceeded_event_emitted: guard.exceeded_event_emitted,
            exceeded: guard.exceeded.clone(),
        }
    }

    /// Pre-call gate called before executing an `llm`, `decide`, or `acp` service.
    ///
    /// Blocks when a hard (`on_exceeded == Fail`) cap has been exceeded, and always blocks
    /// after a [`BudgetViolationKind::UnpricedModel`] violation even if `on_exceeded == Event`.
    pub fn check_before_invoke(&self) -> anyhow::Result<()> {
        if let Some(parent) = &self.parent {
            parent.check_before_invoke()?;
        }
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(violation) = &guard.exceeded
            && (violation.kind.is_unpriced()
                || guard
                    .budget
                    .as_ref()
                    .is_none_or(|b| b.on_exceeded == BudgetExceededAction::Fail))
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
        let projected_tokens = guard
            .totals
            .tokens
            .total_tokens
            .saturating_add(incremental_tokens);
        let projected_cost = guard.totals.metered_cost_usd + incremental_metered_usd;
        if let Some(max_tok) = budget.max_tokens
            && projected_tokens > max_tok
        {
            return Some(BudgetViolation::exceeded(
                BudgetViolationKind::MaxTokens {
                    used: projected_tokens,
                    limit: max_tok,
                },
                guard.totals.unpriced_calls,
            ));
        }
        if let Some(max_usd) = budget.max_cost_usd
            && projected_cost > max_usd
        {
            return Some(BudgetViolation::exceeded(
                BudgetViolationKind::MaxCostUsd {
                    used: projected_cost,
                    limit: max_usd,
                },
                guard.totals.unpriced_calls,
            ));
        }
        None
    }

    /// Records one completed call's usage on this tracker and its ancestors via a single rollup path.
    /// Returns `(local_totals, effective_outcome, unpriced_warning)`.
    pub fn record(
        &self,
        invoke_id: &str,
        state: &str,
        src: &str,
        sample: UsageSample,
    ) -> (UsageTotals, BudgetCheckOutcome, Option<String>) {
        let mut notices = Vec::new();
        let (totals, outcome, unpriced_warn) =
            self.record_inner(invoke_id, state, src, sample, &mut notices);
        for notice in notices {
            if let Some(sink) = notice.sink {
                sink(notice.event_type.to_owned(), notice.payload);
            }
        }
        (totals, outcome, unpriced_warn)
    }

    /// Records one completed call's usage, fires each ancestor's `budget_event_sink`, and returns
    /// `(local_totals, unpriced_warning, log_messages, hard_fail_message)`.
    pub(crate) fn record_and_dispatch(
        &self,
        invoke_id: &str,
        state: &str,
        src: &str,
        sample: UsageSample,
    ) -> (UsageTotals, Option<String>, Vec<String>, Option<String>) {
        let mut notices = Vec::new();
        let (totals, outcome, unpriced_warn) =
            self.record_inner(invoke_id, state, src, sample, &mut notices);
        let mut log_messages = Vec::with_capacity(notices.len());
        for notice in notices {
            log_messages.push(notice.message);
            if let Some(sink) = notice.sink {
                sink(notice.event_type.to_owned(), notice.payload);
            }
        }
        let hard_fail = match outcome {
            BudgetCheckOutcome::ExceededFail(v) => Some(v.message),
            _ => None,
        };
        (totals, unpriced_warn, log_messages, hard_fail)
    }

    fn record_inner(
        &self,
        invoke_id: &str,
        state: &str,
        src: &str,
        sample: UsageSample,
        notices: &mut Vec<PendingBudgetNotice>,
    ) -> (UsageTotals, BudgetCheckOutcome, Option<String>) {
        let (local_totals, local_outcome, unpriced_warning) = {
            let unpriced = sample.billing == ResolvedBilling::Api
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
            let model_key = format_model_key(&sample.provider, &sample.model);
            guard
                .by_model
                .entry(model_key.clone())
                .or_default()
                .add_sample(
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

            let mut warn_msg = None;
            if unpriced && guard.warned_unpriced_models.insert(model_key.clone()) {
                warn_msg = Some(format!(
                    "no pricing found for `{model_key}` (tokens counted; set `billing = \"local\"` or `pricing = model_pricing(...)` to silence)"
                ));
            }

            let outcome = evaluate_budget(&mut guard, &model_key, unpriced);
            (guard.totals.clone(), outcome, warn_msg)
        };

        match &local_outcome {
            BudgetCheckOutcome::Warning(v) => notices.push(PendingBudgetNotice {
                sink: self.budget_event_sink.clone(),
                event_type: BUDGET_WARNING_EVENT,
                payload: violation_payload(v, &local_totals),
                message: v.message.clone(),
            }),
            BudgetCheckOutcome::ExceededEvent(v) => notices.push(PendingBudgetNotice {
                sink: self.budget_event_sink.clone(),
                event_type: BUDGET_EXCEEDED_EVENT,
                payload: violation_payload(v, &local_totals),
                message: v.message.clone(),
            }),
            BudgetCheckOutcome::Ok | BudgetCheckOutcome::ExceededFail(_) => {}
        }

        let parent_fail = self.parent.as_ref().and_then(|parent| {
            let parent_state = match self.scope_prefix.as_deref() {
                Some(prefix) if !prefix.is_empty() => format!("{prefix}.{state}"),
                _ => state.to_owned(),
            };
            let (_, parent_outcome, _) =
                parent.record_inner(invoke_id, &parent_state, src, sample, notices);
            match parent_outcome {
                BudgetCheckOutcome::ExceededFail(v) => Some(BudgetCheckOutcome::ExceededFail(v)),
                _ => None,
            }
        });

        let effective_outcome = match (local_outcome, parent_fail) {
            (BudgetCheckOutcome::ExceededFail(v), _) => BudgetCheckOutcome::ExceededFail(v),
            (_, Some(fail)) => fail,
            (other, None) => other,
        };
        (local_totals, effective_outcome, unpriced_warning)
    }
}

fn format_model_key(provider: &str, model: &str) -> String {
    if provider.is_empty() {
        model.to_owned()
    } else {
        format!("{provider}:{model}")
    }
}

fn violation_payload(v: &BudgetViolation, totals: &UsageTotals) -> serde_json::Value {
    serde_json::json!({
        "metric": v.metric,
        "kind": v.kind,
        "limit": v.limit,
        "actual": v.actual,
        "message": v.message,
        "totals": totals,
    })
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

    if just_hit_unpriced && budget.require_pricing {
        let violation = BudgetViolation::exceeded(
            BudgetViolationKind::UnpricedModel {
                model: model_key.to_owned(),
            },
            inner.totals.unpriced_calls,
        );
        inner.exceeded = Some(violation.clone());
        return BudgetCheckOutcome::ExceededFail(violation);
    }

    if let Some(violation) = check_cap_violation(&budget, &inner.totals) {
        if !inner
            .exceeded
            .as_ref()
            .is_some_and(|v| v.kind.is_unpriced())
        {
            inner.exceeded = Some(violation.clone());
        }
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
        return Some(BudgetViolation::exceeded(
            BudgetViolationKind::MaxTokens {
                used: totals.tokens.total_tokens,
                limit: max_tok,
            },
            totals.unpriced_calls,
        ));
    }
    if let Some(max_in) = budget.max_input_tokens
        && totals.tokens.input_tokens > max_in
    {
        return Some(BudgetViolation::exceeded(
            BudgetViolationKind::MaxInputTokens {
                used: totals.tokens.input_tokens,
                limit: max_in,
            },
            totals.unpriced_calls,
        ));
    }
    if let Some(max_out) = budget.max_output_tokens
        && totals.tokens.output_tokens > max_out
    {
        return Some(BudgetViolation::exceeded(
            BudgetViolationKind::MaxOutputTokens {
                used: totals.tokens.output_tokens,
                limit: max_out,
            },
            totals.unpriced_calls,
        ));
    }
    if let Some(max_usd) = budget.max_cost_usd
        && totals.metered_cost_usd > max_usd
    {
        return Some(BudgetViolation::exceeded(
            BudgetViolationKind::MaxCostUsd {
                used: totals.metered_cost_usd,
                limit: max_usd,
            },
            totals.unpriced_calls,
        ));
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
        return Some(BudgetViolation::warning(
            BudgetViolationKind::MaxCostUsd {
                used: totals.metered_cost_usd,
                limit: max_usd,
            },
            ratio,
        ));
    }
    if let Some(max_tok) = budget.max_tokens {
        #[allow(clippy::cast_precision_loss)]
        let actual = totals.tokens.total_tokens as f64;
        #[allow(clippy::cast_precision_loss)]
        let limit = max_tok as f64;
        if actual >= limit * ratio {
            return Some(BudgetViolation::warning(
                BudgetViolationKind::MaxTokens {
                    used: totals.tokens.total_tokens,
                    limit: max_tok,
                },
                ratio,
            ));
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
    let mut by_source: BTreeMap<(String, String, ResolvedBilling), UsageTotals> = BTreeMap::new();
    for call in &report.calls {
        let kind = driver_display_label(&call.src);
        let model_key = format_model_key(&call.provider, &call.model);
        let unpriced = call.billing == ResolvedBilling::Api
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
                ResolvedBilling::Subscription => ", subscription",
                ResolvedBilling::Local => ", local",
                ResolvedBilling::Api => "",
            };
            let cost_str = if s_tot.unpriced_calls > 0 {
                format!(
                    "{}* ({} unpriced)",
                    format_usd(s_tot.metered_cost_usd),
                    s_tot.unpriced_calls
                )
            } else if *billing == ResolvedBilling::Subscription && s_tot.equivalent_cost_usd > 0.0
            {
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
    if src.is_empty() {
        return "service".to_owned();
    }
    BuiltinService::from_service_name(src)
        .map(BuiltinService::display_kind)
        .unwrap_or(src)
        .to_owned()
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
            BuiltinService::Llm.service_name(),
            UsageSample {
                provider: "custom".into(),
                model: "mystery-7b".into(),
                billing: ResolvedBilling::Api,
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
            BuiltinService::Llm.service_name(),
            UsageSample {
                provider: "custom".into(),
                model: "mystery-7b".into(),
                billing: ResolvedBilling::Api,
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
        assert!(matches!(
            outcome,
            BudgetCheckOutcome::ExceededFail(v)
                if matches!(v.kind, BudgetViolationKind::UnpricedModel { .. })
        ));
        assert!(tracker.check_before_invoke().is_err());
    }

    #[test]
    fn unpriced_model_enforced_even_when_on_exceeded_is_event() {
        let tracker = UsageTracker::new(Some(BudgetDef {
            max_cost_usd: Some(1.0),
            on_exceeded: BudgetExceededAction::Event,
            require_pricing: true,
            ..BudgetDef::default()
        }));
        let (_, outcome, _) = tracker.record(
            "call_1",
            "drafting",
            BuiltinService::Llm.service_name(),
            UsageSample {
                provider: "custom".into(),
                model: "unknown-model".into(),
                billing: ResolvedBilling::Api,
                tokens: TokenUsage {
                    input_tokens: 50,
                    output_tokens: 25,
                    total_tokens: 75,
                    ..TokenUsage::default()
                },
                metered_cost_usd: None,
                equivalent_cost_usd: None,
                cost_source: CostSource::Unpriced,
            },
        );
        assert!(matches!(
            outcome,
            BudgetCheckOutcome::ExceededFail(v)
                if v.kind == BudgetViolationKind::UnpricedModel { model: "custom:unknown-model".into() }
        ));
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
            BuiltinService::Acp.service_name(),
            UsageSample {
                provider: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                billing: ResolvedBilling::Subscription,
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
            BuiltinService::Acp.service_name(),
            UsageSample {
                provider: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                billing: ResolvedBilling::Subscription,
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
        assert!(matches!(
            o2,
            BudgetCheckOutcome::ExceededFail(v)
                if v.kind == BudgetViolationKind::MaxTokens { used: 1100, limit: 1000 }
        ));
    }

    #[test]
    fn child_to_parent_qualified_by_state_avoids_collision() {
        let parent = Arc::new(UsageTracker::new(None));
        let child = UsageTracker::with_parent_and_scope(
            None,
            Some(Arc::clone(&parent)),
            Some("sub_flow".to_owned()),
            None,
        );
        let sample = |cost: f64, tok: u64| UsageSample {
            provider: "test".into(),
            model: "m".into(),
            billing: ResolvedBilling::Api,
            tokens: TokenUsage {
                input_tokens: tok,
                output_tokens: 0,
                total_tokens: tok,
                ..TokenUsage::default()
            },
            metered_cost_usd: Some(cost),
            equivalent_cost_usd: None,
            cost_source: CostSource::ProviderReported,
        };
        parent.record("p1", "work", BuiltinService::Llm.service_name(), sample(0.10, 100));
        child.record("c1", "work", BuiltinService::Llm.service_name(), sample(0.25, 250));

        let parent_report = parent.report();
        assert_eq!(parent_report.totals.calls, 2);
        assert_eq!(parent_report.by_state.len(), 2);
        assert_eq!(parent_report.by_state["work"].tokens.total_tokens, 100);
        assert_eq!(
            parent_report.by_state["sub_flow.work"].tokens.total_tokens,
            250
        );
        assert_eq!(child.report().by_state["work"].tokens.total_tokens, 250);
    }

    #[test]
    fn usage_snapshot_roundtrip_preserves_warned_and_exceeded() {
        let tracker = UsageTracker::new(Some(BudgetDef {
            max_cost_usd: Some(0.10),
            warn_at_ratio: Some(0.5),
            on_exceeded: BudgetExceededAction::Fail,
            ..BudgetDef::default()
        }));
        tracker.record(
            "c1",
            "work",
            BuiltinService::Llm.service_name(),
            UsageSample {
                provider: "test".into(),
                model: "m".into(),
                billing: ResolvedBilling::Api,
                tokens: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                    ..TokenUsage::default()
                },
                metered_cost_usd: Some(0.20),
                equivalent_cost_usd: None,
                cost_source: CostSource::ProviderReported,
            },
        );
        let snap = tracker.snapshot();
        let json = serde_json::to_string(&snap).expect("serialize snapshot");
        let parsed: UsageSnapshot = serde_json::from_str(&json).expect("deserialize snapshot");
        let restored = UsageTracker::from_snapshot(parsed);
        assert_eq!(restored.totals().calls, 1);
        assert!(restored.check_before_invoke().is_err());
        assert!(restored.report().budget_exceeded);
    }
}
