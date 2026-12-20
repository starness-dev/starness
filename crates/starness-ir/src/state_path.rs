use std::fmt;

use crate::StateId;

/// Dot-separated runtime state path (e.g. `<machine_id>.a.b.c` or `a.b.c`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StatePath {
    segments: Vec<StateId>,
}

impl StatePath {
    /// Parses a dot-separated state path string, ignoring empty segments.
    pub fn parse(raw: &str) -> Self {
        let segments = raw
            .split('.')
            .filter(|s| !s.is_empty())
            .map(StateId::from)
            .collect();
        Self { segments }
    }

    pub fn segments(&self) -> &[StateId] {
        &self.segments
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// Returns the deepest (leaf) segment of this path, if non-empty.
    pub fn leaf(&self) -> Option<&StateId> {
        self.segments.last()
    }

    /// Returns a copy with a leading `<machine_id>` segment stripped when present.
    pub fn strip_machine_prefix(&self, machine_id: &str) -> Self {
        if self.segments.len() > 1
            && self
                .segments
                .first()
                .is_some_and(|s| s.as_str() == machine_id)
        {
            Self {
                segments: self.segments[1..].to_vec(),
            }
        } else {
            self.clone()
        }
    }

    /// Renders this path back as a dot-separated string.
    pub fn as_dotted(&self) -> String {
        self.segments
            .iter()
            .map(StateId::as_str)
            .collect::<Vec<_>>()
            .join(".")
    }

    /// Returns `true` when this path's leaf segment equals `state_id`.
    pub fn matches_state_id(&self, state_id: &StateId) -> bool {
        self.leaf() == Some(state_id)
    }

    /// Returns `true` when `query` matches this active path. Rooted queries (`<machine_id>.<path>`)
    /// match only from the machine root; relative queries match any contiguous segment window.
    pub fn matches_query(&self, machine_id: &str, query: &str) -> bool {
        let q = Self::parse(query);
        if q.segments.is_empty() || self.segments.is_empty() {
            return false;
        }
        if self.segments == q.segments {
            return true;
        }
        let rel = self.strip_machine_prefix(machine_id);
        let query_is_rooted = q.segments.len() > 1
            && q.segments
                .first()
                .is_some_and(|s| s.as_str() == machine_id);
        if query_is_rooted {
            let q_rel = q.strip_machine_prefix(machine_id);
            return rel.segments.starts_with(&q_rel.segments);
        }
        if q.segments.len() > rel.segments.len() {
            return false;
        }
        rel.segments
            .windows(q.segments.len())
            .any(|w| w == q.segments.as_slice())
    }
}

impl fmt::Display for StatePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, seg) in self.segments.iter().enumerate() {
            if idx > 0 {
                f.write_str(".")?;
            }
            f.write_str(seg.as_str())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_segments_leaf_and_strips_machine_prefix() {
        let full = StatePath::parse("order_flow.processing.charging");
        assert_eq!(
            full.segments(),
            &[
                StateId::from("order_flow"),
                StateId::from("processing"),
                StateId::from("charging"),
            ]
        );
        assert_eq!(full.leaf(), Some(&StateId::from("charging")));

        let rel = full.strip_machine_prefix("order_flow");
        assert_eq!(rel.as_dotted(), "processing.charging");
        assert_eq!(rel.strip_machine_prefix("order_flow"), rel);

        let single = StatePath::parse("order_flow");
        assert_eq!(single.strip_machine_prefix("order_flow"), single);
    }

    #[test]
    fn matches_query_covers_root_leaf_relative_full_and_intermediate_states() {
        let active = StatePath::parse("wf.parent.mid.leaf");
        assert!(active.matches_query("wf", "wf.parent.mid.leaf"));
        assert!(active.matches_query("wf", "parent.mid.leaf"));
        assert!(active.matches_query("wf", "parent"));
        assert!(active.matches_query("wf", "wf.parent"));
        assert!(active.matches_query("wf", "mid"));
        assert!(active.matches_query("wf", "wf.parent.mid"));
        assert!(active.matches_query("wf", "parent.mid"));
        assert!(active.matches_query("wf", "mid.leaf"));
        assert!(active.matches_query("wf", "leaf"));
        assert!(!active.matches_query("wf", "wf.leaf"));
        assert!(!active.matches_query("wf", "wf.mid"));

        assert!(!active.matches_query("wf", "wf"));
        assert!(!active.matches_query("wf", "par"));
        assert!(!active.matches_query("wf", "other"));
        assert!(!active.matches_query("wf", ""));
    }

    #[test]
    fn matches_state_id_checks_leaf_segment() {
        let active = StatePath::parse("wf.working.thinking");
        assert!(active.matches_state_id(&StateId::from("thinking")));
        assert!(!active.matches_state_id(&StateId::from("working")));
        assert!(StatePath::parse("idle").matches_state_id(&StateId::from("idle")));
    }

    #[test]
    fn matches_query_edge_cases_rooted_vs_relative_and_dots() {
        // Repeated segment matching machine id: rooted query anchors at machine root,
        // relative query matches any contiguous window.
        let active = StatePath::parse("m.outer.m.leaf");
        assert!(active.matches_query("m", "m.outer"));
        assert!(active.matches_query("m", "m.outer.m"));
        assert!(!active.matches_query("m", "m.leaf"));
        assert!(active.matches_query("m", "outer.m"));
        assert!(active.matches_query("m", "outer.m.leaf"));

        // Empty and dot-only paths/queries never match.
        assert!(!StatePath::parse("").matches_query("m", "a"));
        assert!(!StatePath::parse("...").matches_query("m", "a"));
        assert!(!active.matches_query("m", "..."));

        // Query longer than active path does not match.
        assert!(!StatePath::parse("m.a").matches_query("m", "a.b.c"));
        assert!(!StatePath::parse("m.a").matches_query("m", "m.a.b"));

        // Unprefixed active path supports relative matches, rooted queries for its machine,
        // and rejects queries rooted at a different prefix.
        let unprefixed = StatePath::parse("parent.child");
        assert!(unprefixed.matches_query("other", "child"));
        assert!(unprefixed.matches_query("other", "parent.child"));
        assert!(unprefixed.matches_query("other", "other.parent"));
        assert!(!unprefixed.matches_query("other", "wrong.parent"));
    }
}
