//! Canonical UI ontology types shared across IR validation, Web UI, and TUI renderers.

use serde::{Deserialize, Serialize};

/// Canonical set of 21 `json-render` UI widgets supported by Starness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WidgetKind {
    Stack,
    Card,
    Markdown,
    KeyValue,
    Table,
    Badge,
    Alert,
    TextInput,
    Textarea,
    Select,
    MultiSelect,
    Button,
    Confirm,
    MarkdownReview,
    DiffReview,
    Conversation,
    PromptInput,
    ToolCall,
    Reasoning,
    TaskList,
    Terminal,
}

impl WidgetKind {
    /// Ordered slice of all 21 canonical widget kinds.
    pub const ALL: &'static [Self] = &[
        Self::Stack,
        Self::Card,
        Self::Markdown,
        Self::KeyValue,
        Self::Table,
        Self::Badge,
        Self::Alert,
        Self::TextInput,
        Self::Textarea,
        Self::Select,
        Self::MultiSelect,
        Self::Button,
        Self::Confirm,
        Self::MarkdownReview,
        Self::DiffReview,
        Self::Conversation,
        Self::PromptInput,
        Self::ToolCall,
        Self::Reasoning,
        Self::TaskList,
        Self::Terminal,
    ];

    /// Returns all canonical widget kinds.
    pub fn all() -> &'static [Self] {
        Self::ALL
    }

    /// Parses a widget type name as emitted in `.ui.json` specs.
    pub fn from_str_name(raw: &str) -> Option<Self> {
        match raw {
            "Stack" => Some(Self::Stack),
            "Card" => Some(Self::Card),
            "Markdown" => Some(Self::Markdown),
            "KeyValue" => Some(Self::KeyValue),
            "Table" => Some(Self::Table),
            "Badge" => Some(Self::Badge),
            "Alert" => Some(Self::Alert),
            "TextInput" => Some(Self::TextInput),
            "Textarea" => Some(Self::Textarea),
            "Select" => Some(Self::Select),
            "MultiSelect" => Some(Self::MultiSelect),
            "Button" => Some(Self::Button),
            "Confirm" => Some(Self::Confirm),
            "MarkdownReview" => Some(Self::MarkdownReview),
            "DiffReview" => Some(Self::DiffReview),
            "Conversation" => Some(Self::Conversation),
            "PromptInput" => Some(Self::PromptInput),
            "ToolCall" => Some(Self::ToolCall),
            "Reasoning" => Some(Self::Reasoning),
            "TaskList" => Some(Self::TaskList),
            "Terminal" => Some(Self::Terminal),
            _ => None,
        }
    }

    /// Returns the canonical `.ui.json` widget type name.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Stack => "Stack",
            Self::Card => "Card",
            Self::Markdown => "Markdown",
            Self::KeyValue => "KeyValue",
            Self::Table => "Table",
            Self::Badge => "Badge",
            Self::Alert => "Alert",
            Self::TextInput => "TextInput",
            Self::Textarea => "Textarea",
            Self::Select => "Select",
            Self::MultiSelect => "MultiSelect",
            Self::Button => "Button",
            Self::Confirm => "Confirm",
            Self::MarkdownReview => "MarkdownReview",
            Self::DiffReview => "DiffReview",
            Self::Conversation => "Conversation",
            Self::PromptInput => "PromptInput",
            Self::ToolCall => "ToolCall",
            Self::Reasoning => "Reasoning",
            Self::TaskList => "TaskList",
            Self::Terminal => "Terminal",
        }
    }

    /// Returns the prop keys on this widget that carry static statechart event names.
    pub const fn event_prop_names(&self) -> &'static [&'static str] {
        match self {
            Self::Button => &["event"],
            Self::Confirm => &["confirm_event", "cancel_event"],
            Self::MarkdownReview | Self::DiffReview => &[
                "approve_event",
                "revise_event",
                "reject_event",
                "comment_event",
                "submit_event",
            ],
            Self::PromptInput => &["submit_event", "interrupt_event"],
            Self::Stack
            | Self::Card
            | Self::Markdown
            | Self::KeyValue
            | Self::Table
            | Self::Badge
            | Self::Alert
            | Self::TextInput
            | Self::Textarea
            | Self::Select
            | Self::MultiSelect
            | Self::Conversation
            | Self::ToolCall
            | Self::Reasoning
            | Self::TaskList
            | Self::Terminal => &[],
        }
    }
}

/// Unified-diff coordinate side used to disambiguate deleted, added, and context lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    Old,
    New,
    Context,
}

/// Explicit review comment anchor.
///
/// Externally tagged (default serde representation) to avoid internally tagged enums with numeric
/// fields under `serde_json/arbitrary_precision` (`serde-rs/json#505`).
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
    fn widget_kind_round_trips_all_canonical_widgets() {
        assert_eq!(WidgetKind::all().len(), 21);
        for &kind in WidgetKind::all() {
            assert_eq!(WidgetKind::from_str_name(kind.as_str()), Some(kind));
        }
        assert_eq!(WidgetKind::from_str_name("NotAWidget"), None);
        assert_eq!(
            WidgetKind::Confirm.event_prop_names(),
            &["confirm_event", "cancel_event"]
        );
        assert_eq!(WidgetKind::Button.event_prop_names(), &["event"]);
        assert_eq!(
            WidgetKind::PromptInput.event_prop_names(),
            &["submit_event", "interrupt_event"]
        );
        assert!(WidgetKind::DiffReview.event_prop_names().contains(&"reject_event"));
        assert!(WidgetKind::MarkdownReview.event_prop_names().contains(&"comment_event"));
    }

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
