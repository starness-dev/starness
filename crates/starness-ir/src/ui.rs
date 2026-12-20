//! Shared HITL review anchor and comment payload types.
//!
//! Kept independent of any closed widget catalog so `.ui.json` stays open to dynamic widgets
//! while Web UI, TUI, and workflows share explicit review coordinates.

use serde::{Deserialize, Serialize};

/// Side of a unified diff line referenced by a review comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    Old,
    New,
    Context,
}

/// Externally tagged review anchor (safe under `serde_json/arbitrary_precision`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewAnchor {
    Overview,
    Diff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<String>,
        side: DiffSide,
        line: u32,
    },
    Markdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heading: Option<String>,
        line: u32,
    },
}

/// Explicit structured comment attached during HITL Markdown or diff review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewComment {
    pub anchor: ReviewAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    pub comment: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_anchor_and_comment_serde_round_trip_with_arbitrary_precision() {
        let samples = vec![
            ReviewComment {
                anchor: ReviewAnchor::Overview,
                quote: None,
                comment: "Check overall scope".to_owned(),
            },
            ReviewComment {
                anchor: ReviewAnchor::Diff {
                    file: Some("src/main.rs".to_owned()),
                    side: DiffSide::Old,
                    line: 13,
                },
                quote: Some("-    old_call();".to_owned()),
                comment: "Keep fallback".to_owned(),
            },
            ReviewComment {
                anchor: ReviewAnchor::Markdown {
                    heading: Some("Steps".to_owned()),
                    line: 42,
                },
                quote: Some("Run tests".to_owned()),
                comment: "Specify command".to_owned(),
            },
        ];
        for sample in samples {
            let encoded = serde_json::to_string(&sample).expect("serialize ReviewComment");
            let decoded: ReviewComment =
                serde_json::from_str(&encoded).expect("deserialize ReviewComment");
            assert_eq!(decoded, sample);
        }
    }
}
