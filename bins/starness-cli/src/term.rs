//! TTY-aware ANSI color helpers and rich check/test summary formatting.

use std::io::IsTerminal;
use std::time::Duration;

use starness_starlark::CompiledChart;

/// Evaluates whether ANSI colors should be emitted using standard env & TTY precedence:
/// 1. Non-empty `NO_COLOR` always disables color.
/// 2. Non-empty, non-`"0"` `CLICOLOR_FORCE` forces color even when output is piped.
/// 3. `CLICOLOR=0` disables color.
/// 4. Otherwise color is enabled only when the destination stream is an interactive TTY.
pub fn should_color_with(
    is_tty: bool,
    no_color: Option<&str>,
    clicolor_force: Option<&str>,
    clicolor: Option<&str>,
) -> bool {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if clicolor_force.is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    if clicolor == Some("0") {
        return false;
    }
    is_tty
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Returns `true` when ANSI color should be emitted on stdout.
pub fn should_color_stdout() -> bool {
    let no_color = env_opt("NO_COLOR");
    let force = env_opt("CLICOLOR_FORCE");
    let clicolor = env_opt("CLICOLOR");
    should_color_with(
        std::io::stdout().is_terminal(),
        no_color.as_deref(),
        force.as_deref(),
        clicolor.as_deref(),
    )
}

/// Returns `true` when ANSI color should be emitted on stderr.
pub fn should_color_stderr() -> bool {
    let no_color = env_opt("NO_COLOR");
    let force = env_opt("CLICOLOR_FORCE");
    let clicolor = env_opt("CLICOLOR");
    should_color_with(
        std::io::stderr().is_terminal(),
        no_color.as_deref(),
        force.as_deref(),
        clicolor.as_deref(),
    )
}

/// Lightweight ANSI text styler controlled by a boolean flag.
#[derive(Debug, Clone, Copy)]
pub struct Paint {
    pub enabled: bool,
}

impl Paint {
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    pub fn stdout() -> Self {
        Self::new(should_color_stdout())
    }

    pub fn stderr() -> Self {
        Self::new(should_color_stderr())
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    pub fn green_bold(&self, text: &str) -> String {
        self.wrap("1;32", text)
    }

    pub fn red_bold(&self, text: &str) -> String {
        self.wrap("1;31", text)
    }

    pub fn yellow_bold(&self, text: &str) -> String {
        self.wrap("1;33", text)
    }

    pub fn cyan_bold(&self, text: &str) -> String {
        self.wrap("1;36", text)
    }

    pub fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }
}

/// Formats an elapsed duration cleanly as milliseconds (`14ms`) or seconds (`1.25s`).
pub fn format_elapsed(dur: Duration) -> String {
    let ms = dur.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.2}s", dur.as_secs_f64())
    }
}

/// Formats the per-chart static check breakdown line printed below `OK ...` on `starness check`.
pub fn format_chart_check_details(
    compiled: &CompiledChart,
    elapsed: Duration,
    paint: Paint,
) -> String {
    let stats = compiled.ir.ir_summary();
    let mut kinds = Vec::new();
    if stats.compound_states > 0 {
        kinds.push(format!("{} compound", stats.compound_states));
    }
    if stats.parallel_states > 0 {
        kinds.push(format!("{} parallel", stats.parallel_states));
    }
    if stats.final_states > 0 {
        kinds.push(format!("{} final", stats.final_states));
    }
    if stats.history_states > 0 {
        kinds.push(format!("{} history", stats.history_states));
    }
    let state_word = if stats.total_states == 1 {
        "state"
    } else {
        "states"
    };
    let state_desc = if kinds.is_empty() {
        format!("{} {state_word}", stats.total_states)
    } else {
        format!("{} {state_word} ({})", stats.total_states, kinds.join(", "))
    };
    let tr_word = if stats.transitions == 1 {
        "transition"
    } else {
        "transitions"
    };
    let invoke_desc = if stats.invokes > 0 {
        let inv_word = if stats.invokes == 1 {
            "invoke"
        } else {
            "invokes"
        };
        format!(" · {} {inv_word}", stats.invokes)
    } else {
        String::new()
    };

    let rec_count = compiled.type_registry.shapes.len();
    let rec_word = if rec_count == 1 { "record" } else { "records" };
    let out_count = compiled.ir.schema.final_outputs.len();
    let schemas_desc = if out_count > 0 {
        format!("schemas: {rec_count} {rec_word}, {out_count} typed output(s)")
    } else {
        format!("schemas: {rec_count} {rec_word}")
    };

    let secrets_desc = if stats.secrets_in_invokes > 0 {
        format!(
            "secrets: context isolation ok ({} outbound)",
            stats.secrets_in_invokes
        )
    } else {
        "secrets: context isolation ok".to_owned()
    };

    let timing = format_elapsed(elapsed);
    let body = format!(
        "{state_desc} · {} {tr_word}{invoke_desc} · reachability & Harel ok · {schemas_desc} · {secrets_desc} · {timing} · $0 spent",
        stats.transitions
    );
    format!("   {} {}", paint.green_bold("✓"), paint.dim(&body))
}

#[cfg(test)]
mod tests {
    use super::should_color_with;

    #[test]
    fn color_policy_respects_tty_no_color_and_clicolor_force() {
        assert!(!should_color_with(false, None, None, None));
        assert!(should_color_with(true, None, None, None));
        assert!(should_color_with(false, None, Some("1"), None));
        assert!(!should_color_with(true, Some("1"), None, None));
        assert!(!should_color_with(false, Some("1"), Some("1"), None));
        assert!(should_color_with(true, Some(""), None, None));
        assert!(!should_color_with(true, None, None, Some("0")));
        assert!(!should_color_with(false, None, Some("0"), None));
    }
}
