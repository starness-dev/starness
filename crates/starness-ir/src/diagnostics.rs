//! Spanned IR diagnostics, fuzzy suggestions, and Rust-style source snippet formatting.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use strsim::{damerau_levenshtein, jaro_winkler};

use crate::{IrValidationError, StateId, WidgetKind};

/// 1-based source location captured from a Starlark file or definition.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceSpan {
    pub file: String,
    /// 1-based start line.
    pub line: u32,
    /// 1-based start column (in Unicode scalar values).
    pub col: u32,
    /// 1-based end line.
    pub end_line: u32,
    /// 1-based end column (exclusive, in Unicode scalar values).
    pub end_col: u32,
}

impl SourceSpan {
    /// Creates a normalized 1-based span.
    pub fn new(
        file: impl Into<String>,
        line: u32,
        col: u32,
        end_line: u32,
        end_col: u32,
    ) -> Self {
        let line = line.max(1);
        let col = col.max(1);
        let end_line = end_line.max(line);
        let end_col = if end_line == line {
            end_col.max(col)
        } else {
            end_col.max(1)
        };
        Self {
            file: file.into(),
            line,
            col,
            end_line,
            end_col,
        }
    }
}

impl fmt::Display for SourceSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.file, self.line, self.col)
    }
}

/// Severity level for rendered diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

impl DiagnosticSeverity {
    /// Lowercase severity prefix matching Rust compiler diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// Generic spanned diagnostic rendered with `error[code]: ...` / source snippets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpannedDiagnostic {
    pub severity: DiagnosticSeverity,
    pub code: String,
    pub message: String,
    pub span: Option<SourceSpan>,
    pub help: Option<String>,
    pub notes: Vec<String>,
}

/// Spanned IR validation diagnostic pairing [`IrValidationError`] with source context and help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrDiagnostic {
    pub error: IrValidationError,
    pub span: Option<SourceSpan>,
    pub help: Option<String>,
    pub notes: Vec<String>,
}

impl IrDiagnostic {
    /// Constructs a diagnostic without hints or notes.
    pub fn new(error: IrValidationError, span: Option<SourceSpan>) -> Self {
        Self {
            error,
            span,
            help: None,
            notes: Vec::new(),
        }
    }

    /// Attaches an actionable `= help:` hint.
    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Attaches an extra `= note:` line.
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Returns the stable kebab-case error code for this diagnostic.
    pub fn code(&self) -> &'static str {
        self.error.code()
    }

    /// Converts this IR diagnostic into a generic renderable [`SpannedDiagnostic`].
    pub fn to_spanned(&self) -> SpannedDiagnostic {
        SpannedDiagnostic {
            severity: DiagnosticSeverity::Error,
            code: self.code().to_owned(),
            message: self.error.to_string(),
            span: self.span.clone(),
            help: self.help.clone(),
            notes: self.notes.clone(),
        }
    }
}

impl fmt::Display for IrDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error[{}]: {}", self.code(), self.error)?;
        if let Some(span) = &self.span {
            write!(f, " ({span})")?;
        }
        if let Some(help) = &self.help {
            write!(f, " [help: {help}]")?;
        }
        Ok(())
    }
}

/// Options controlling rendered diagnostic output.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiagnosticRenderOptions {
    pub color: bool,
}

/// Candidate names supplied while building default hints for [`IrValidationError`].
pub(crate) struct HintCandidates<'a> {
    pub all_states: &'a [String],
    pub local_states: Option<&'a [String]>,
}

impl IrValidationError {
    /// Default remediation help message for [`Self::SecretInContext`].
    pub fn secret_in_context_help(path: &str) -> String {
        format!(
            "remove `secret(...)` from `{path}` in `context`; pass `secret(...)` only in outbound `invoke(...)` inputs or headers"
        )
    }

    /// Returns a stable kebab-case diagnostic code for each validation variant.
    pub fn code(&self) -> &'static str {
        match self {
            Self::DuplicateStateId { .. } => "duplicate-state-id",
            Self::EmptyCompoundState { .. } => "empty-compound-state",
            Self::EmptyParallelState { .. } => "empty-parallel-state",
            Self::MissingInitialState { .. } => "missing-initial-state",
            Self::InvalidHistoryPlacement { .. } => "invalid-history-placement",
            Self::UnknownTargetState { .. } => "unknown-target",
            Self::AmbiguousTarget { .. } => "ambiguous-target",
            Self::ConflictingTargets { .. } => "conflicting-targets",
            Self::UnknownStateInGuard { .. } => "unknown-state-in-guard",
            Self::AmbiguousStateInGuard { .. } => "ambiguous-state-in-guard",
            Self::UnreachableState { .. } => "unreachable-state",
            Self::SecretInContext { .. } => "secret-taint",
            Self::UnknownUiState { .. } => "unknown-ui-state",
            Self::UnknownUiWidget { .. } => "unknown-ui-widget",
            Self::UnknownUiEvent { .. } => "unknown-ui-event",
            Self::InvalidBudget { .. } => "invalid-budget",
            Self::StateChartInvokeCycle { .. } => "statechart-invoke-cycle",
            Self::InvalidStateChartInvoke { .. } => "invalid-statechart-invoke",
        }
    }

    pub(crate) fn default_help(&self, candidates: &HintCandidates<'_>) -> Option<String> {
        match self {
            Self::DuplicateStateId { state, .. } => Some(format!(
                "state IDs must be unique across the whole statechart; rename or namespace `{state}`"
            )),
            Self::EmptyCompoundState { state } => Some(format!(
                "add at least one non-history child state inside `compound_state` `{state}`"
            )),
            Self::EmptyParallelState { state } => Some(format!(
                "add at least one region inside `parallel_state` `{state}`"
            )),
            Self::MissingInitialState { initial, .. } => {
                let pool = candidates.local_states.unwrap_or(candidates.all_states);
                if let Some(suggestion) = did_you_mean(
                    initial.as_str(),
                    pool.iter().map(String::as_str),
                ) {
                    Some(format!("did you mean `initial = {suggestion}`?"))
                } else {
                    Some("set `initial` to a key declared in its immediate `states` dictionary".to_owned())
                }
            }
            Self::InvalidHistoryPlacement { state } => Some(format!(
                "nest history pseudo-state `{state}` directly inside a `compound_state`'s `states = {{...}}`"
            )),
            Self::UnknownTargetState { target, .. } => {
                if let Some(suggestion) = did_you_mean(
                    target.as_str(),
                    candidates.all_states.iter().map(String::as_str),
                ) {
                    Some(format!(
                        "did you mean `{suggestion}`? Otherwise declare state `{target}` in `states = {{...}}`"
                    ))
                } else {
                    Some(format!(
                        "declare `{target}` in `states = {{...}}` or fix the transition target"
                    ))
                }
            }
            Self::AmbiguousTarget {
                target, candidates, ..
            } => Some(format!(
                "qualify target `{target}` with a dotted state path (e.g. {})",
                candidates.join(" or ")
            )),
            Self::ConflictingTargets { .. } => Some(
                "multi-target transitions may only target states in distinct regions of a common `parallel_state` ancestor"
                    .to_owned(),
            ),
            Self::UnknownStateInGuard { target, .. } => {
                if let Some(suggestion) = did_you_mean(
                    target.as_str(),
                    candidates.all_states.iter().map(String::as_str),
                ) {
                    Some(format!("did you mean `state_in({suggestion})`?"))
                } else {
                    Some(format!(
                        "declare `{target}` in `states = {{...}}` or check the `StateId` passed to `state_in(...)`"
                    ))
                }
            }
            Self::AmbiguousStateInGuard {
                target, candidates, ..
            } => Some(format!(
                "qualify `state_in({target})` with a dotted state path (e.g. {})",
                candidates.join(" or ")
            )),
            Self::UnreachableState { state, .. } => Some(format!(
                "add a transition, `always`, `after`, `on_done`, or `invoke` outcome leading to `{state}`, set `initial = {state}`, or remove the unused state"
            )),
            Self::SecretInContext { path } => Some(Self::secret_in_context_help(path)),
            Self::UnknownUiState { state, .. } => {
                if let Some(suggestion) = did_you_mean(
                    state.as_str(),
                    candidates.all_states.iter().map(String::as_str),
                ) {
                    Some(format!("did you mean state `{suggestion}`?"))
                } else {
                    Some(format!(
                        "declare `{state}` in the statechart or update the UI view-sheet key"
                    ))
                }
            }
            Self::UnknownUiWidget { widget, .. } => {
                if let Some(suggestion) = did_you_mean(
                    widget.as_str(),
                    WidgetKind::all().iter().map(WidgetKind::as_str),
                ) {
                    Some(format!("did you mean widget `{suggestion}`?"))
                } else {
                    Some(format!(
                        "replace `{widget}` with a canonical widget kind ({})",
                        WidgetKind::all()
                            .iter()
                            .map(WidgetKind::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                }
            }
            Self::UnknownUiEvent {
                state,
                event,
                allowed,
            } => {
                if let Some(suggestion) = did_you_mean(event, allowed.iter().map(String::as_str)) {
                    return Some(format!(
                        "did you mean event `{suggestion}`? Otherwise add a transition for `{event}` on `{state}` (or an ancestor)"
                    ));
                }
                Some(format!(
                    "add a non-forbidden handler for `{event}` on `{state}` (or an ancestor), or update the UI action"
                ))
            }
            Self::InvalidBudget { .. } => Some(
                "ensure token/cost limits are positive and `warn_at_ratio` is strictly between 0.0 and 1.0"
                    .to_owned(),
            ),
            Self::StateChartInvokeCycle { .. } => Some(
                "break the cycle or pass `max_depth = <n>` on `invoke_statechart(...)` if bounded recursion is intended"
                    .to_owned(),
            ),
            Self::InvalidStateChartInvoke { .. } => Some(
                "verify the child `statechart` reference, its `initial` state, and any child state/schema bindings"
                    .to_owned(),
            ),
        }
    }
}

/// Finds the closest fuzzy match to `needle` among `candidates`, if sufficiently close.
pub fn did_you_mean<'a>(
    needle: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let needle_low = needle.to_ascii_lowercase();
    let needle_chars = needle_low.chars().count();
    if needle_chars == 0 {
        return None;
    }

    let mut best: Option<(f64, usize, &'a str)> = None;
    for cand in candidates {
        if cand.is_empty() || cand == needle {
            continue;
        }
        let cand_low = cand.to_ascii_lowercase();
        let jw = jaro_winkler(&needle_low, &cand_low);
        let dist = damerau_levenshtein(&needle_low, &cand_low);
        let max_dist = if needle_chars >= 6 { 2 } else { 1 };
        let matches = if needle_chars <= 2 {
            needle_low == cand_low
                || (jw >= 0.85 && cand_low.starts_with(&needle_low))
        } else {
            needle_low == cand_low || jw >= 0.78 || (dist <= max_dist && jw >= 0.6)
        };
        if !matches {
            continue;
        }
        let replace = match best {
            None => true,
            Some((best_jw, best_dist, best_name)) => {
                dist < best_dist
                    || (dist == best_dist
                        && (jw > best_jw + f64::EPSILON
                            || ((jw - best_jw).abs() <= f64::EPSILON && cand < best_name)))
            }
        };
        if replace {
            best = Some((jw, dist, cand));
        }
    }

    best.map(|(_, _, s)| s.to_owned())
}

/// Formats a list of [`IrDiagnostic`] values with Rust-style source snippets.
pub fn format_ir_diagnostics(
    diagnostics: &[IrDiagnostic],
    sources: &HashMap<String, String>,
    opts: DiagnosticRenderOptions,
) -> String {
    let spanned: Vec<SpannedDiagnostic> = diagnostics.iter().map(IrDiagnostic::to_spanned).collect();
    format_spanned_diagnostics(&spanned, sources, opts)
}

/// Formats multiple [`SpannedDiagnostic`] values separated by blank lines.
pub fn format_spanned_diagnostics(
    diagnostics: &[SpannedDiagnostic],
    sources: &HashMap<String, String>,
    opts: DiagnosticRenderOptions,
) -> String {
    diagnostics
        .iter()
        .map(|d| format_spanned_diagnostic(d, sources, opts))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Renders one [`SpannedDiagnostic`] with optional source snippet, caret underline, help, and notes.
pub fn format_spanned_diagnostic(
    diag: &SpannedDiagnostic,
    sources: &HashMap<String, String>,
    opts: DiagnosticRenderOptions,
) -> String {
    let mut out = String::new();
    let palette = AnsiPalette::new(opts.color, diag.severity);

    // Header: error[code]: message
    out.push_str(palette.sev_bold);
    out.push_str(diag.severity.label());
    if !diag.code.is_empty() {
        out.push('[');
        out.push_str(&diag.code);
        out.push(']');
    }
    out.push_str(palette.reset);
    out.push_str(palette.msg_bold);
    out.push_str(": ");
    out.push_str(&diag.message);
    out.push_str(palette.reset);

    let pad_width = diag
        .span
        .as_ref()
        .map_or(2, |s| s.line.to_string().len().max(2));
    let pad = " ".repeat(pad_width);

    if let Some(span) = &diag.span {
        out.push('\n');
        out.push_str(&pad);
        out.push_str(palette.gutter_bold);
        out.push_str("--> ");
        out.push_str(palette.reset);
        out.push_str(&span.to_string());

        if let Some(raw_line) = lookup_source_line(sources, &span.file, span.line) {
            let expanded = expand_tabs(raw_line);
            let start_vis = visual_col(raw_line, span.col.saturating_sub(1) as usize);
            let caret_len = if span.end_line == span.line && span.end_col > span.col {
                let end_vis = visual_col(raw_line, span.end_col.saturating_sub(1) as usize);
                end_vis.saturating_sub(start_vis).max(1)
            } else {
                let trimmed_len = expanded.trim_end().chars().count();
                trimmed_len.saturating_sub(start_vis).max(1)
            };

            let line_num = span.line.to_string();
            out.push('\n');
            out.push_str(&pad);
            out.push(' ');
            out.push_str(palette.gutter_bold);
            out.push('|');
            out.push_str(palette.reset);

            out.push('\n');
            out.push_str(palette.gutter_bold);
            out.push_str(&format!("{line_num:>pad_width$} |"));
            out.push_str(palette.reset);
            out.push(' ');
            out.push_str(&expanded);

            out.push('\n');
            out.push_str(&pad);
            out.push(' ');
            out.push_str(palette.gutter_bold);
            out.push('|');
            out.push_str(palette.reset);
            out.push(' ');
            out.push_str(&" ".repeat(start_vis));
            out.push_str(palette.sev_bold);
            out.push_str(&"^".repeat(caret_len));
            out.push_str(palette.reset);
        }
    }

    if let Some(help) = &diag.help {
        out.push('\n');
        out.push_str(&pad);
        out.push(' ');
        out.push_str(palette.gutter_bold);
        out.push('=');
        out.push_str(palette.reset);
        out.push(' ');
        out.push_str(palette.help_bold);
        out.push_str("help:");
        out.push_str(palette.reset);
        out.push(' ');
        out.push_str(help);
    }

    for note in &diag.notes {
        out.push('\n');
        out.push_str(&pad);
        out.push(' ');
        out.push_str(palette.gutter_bold);
        out.push('=');
        out.push_str(palette.reset);
        out.push(' ');
        out.push_str(palette.note_bold);
        out.push_str("note:");
        out.push_str(palette.reset);
        out.push(' ');
        out.push_str(note);
    }

    out
}

pub(crate) fn state_list_note(machine_id: &str, machine_span: Option<&SourceSpan>, all_states: &[String]) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(span) = machine_span {
        parts.push(format!("in statechart `{machine_id}` at {span}"));
    }
    if !all_states.is_empty() && all_states.len() <= 16 {
        parts.push(format!("declared states: `{}`", all_states.join("`, `")));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

pub(crate) fn collect_local_state_names<'a>(
    keys: impl IntoIterator<Item = &'a StateId>,
) -> Vec<String> {
    keys.into_iter().map(|k| k.as_str().to_owned()).collect()
}

fn lookup_source_line<'a>(
    sources: &'a HashMap<String, String>,
    file: &str,
    line: u32,
) -> Option<&'a str> {
    let content = lookup_source_text(sources, file)?;
    let idx = line.saturating_sub(1) as usize;
    content.lines().nth(idx)
}

fn normalize_lookup_path(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\\') && !raw.starts_with("./") {
        return Cow::Borrowed(raw);
    }
    let replaced = raw.replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    Cow::Owned(trimmed.to_owned())
}

fn lookup_source_text<'a>(sources: &'a HashMap<String, String>, file: &str) -> Option<&'a str> {
    if let Some(exact) = sources.get(file) {
        return Some(exact.as_str());
    }
    let normalized = normalize_lookup_path(file);
    if normalized.is_empty() {
        return None;
    }
    let file_suffix = format!("/{normalized}");
    let mut exact_norm: Option<&str> = None;
    let mut suffix_match: Option<&str> = None;
    let mut suffix_ambiguous = false;

    for (k, v) in sources {
        let kn = normalize_lookup_path(k);
        if kn.is_empty() {
            continue;
        }
        if kn == normalized {
            if exact_norm.is_some() {
                return None;
            }
            exact_norm = Some(v.as_str());
        } else if kn.ends_with(&file_suffix) || normalized.ends_with(&format!("/{kn}")) {
            if suffix_match.is_some() {
                suffix_ambiguous = true;
            } else {
                suffix_match = Some(v.as_str());
            }
        }
    }

    if let Some(hit) = exact_norm {
        Some(hit)
    } else if !suffix_ambiguous {
        suffix_match
    } else {
        None
    }
}

fn expand_tabs(line: &str) -> String {
    let trimmed = line.trim_end_matches('\r');
    if !trimmed.contains('\t') {
        return trimmed.to_owned();
    }
    let mut out = String::with_capacity(trimmed.len() + 8);
    for ch in trimmed.chars() {
        if ch == '\t' {
            out.push_str("    ");
        } else {
            out.push(ch);
        }
    }
    out
}

fn visual_col(raw_line: &str, char_col: usize) -> usize {
    let mut vis = 0usize;
    for ch in raw_line.trim_end_matches('\r').chars().take(char_col) {
        if ch == '\t' {
            vis += 4;
        } else {
            vis += 1;
        }
    }
    vis
}

struct AnsiPalette {
    sev_bold: &'static str,
    msg_bold: &'static str,
    gutter_bold: &'static str,
    help_bold: &'static str,
    note_bold: &'static str,
    reset: &'static str,
}

impl AnsiPalette {
    fn new(color: bool, severity: DiagnosticSeverity) -> Self {
        if !color {
            return Self {
                sev_bold: "",
                msg_bold: "",
                gutter_bold: "",
                help_bold: "",
                note_bold: "",
                reset: "",
            };
        }
        let sev_bold = match severity {
            DiagnosticSeverity::Error => "\x1b[1;31m",
            DiagnosticSeverity::Warning => "\x1b[1;33m",
        };
        Self {
            sev_bold,
            msg_bold: "\x1b[1m",
            gutter_bold: "\x1b[1;34m",
            help_bold: "\x1b[1;32m",
            note_bold: "\x1b[1;36m",
            reset: "\x1b[0m",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_source_text_normalizes_paths_and_rejects_ambiguous_suffixes() {
        let mut sources = HashMap::new();
        sources.insert("/repo/a/workflow.star".to_owned(), "from_a".to_owned());
        sources.insert("/repo/b/workflow.star".to_owned(), "from_b".to_owned());

        assert_eq!(lookup_source_text(&sources, "/repo/a/workflow.star"), Some("from_a"));
        assert_eq!(lookup_source_text(&sources, "a/workflow.star"), Some("from_a"));
        assert_eq!(lookup_source_text(&sources, "././b\\workflow.star"), Some("from_b"));
        assert_eq!(lookup_source_text(&sources, "workflow.star"), None);
        assert_eq!(lookup_source_text(&sources, "./workflow.star"), None);

        let mut single = HashMap::new();
        single.insert("sub/chart.star".to_owned(), "only".to_owned());
        assert_eq!(lookup_source_text(&single, "./sub\\chart.star"), Some("only"));
        assert_eq!(lookup_source_text(&single, "chart.star"), Some("only"));
    }
}
