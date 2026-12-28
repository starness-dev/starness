//! Lossless simplified statechart graph derived directly from [`MachineDef`].
//!
//! Used by `starness diagram --format json`, `GET /machines/:m/diagram?format=graph`,
//! the built-in Web UI (Mini & Summary Pure Constellation views), and docs/catalog renderers.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::{
    ActiveStateBody, BuiltinService, DelayRef, MachineDef, OutcomeDef, ServiceRef, StateId,
    StateKind, StateNodeDef,
};

/// Semantic category of a node in a [`SimplifiedGraph`], derived directly from IR invokes and events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagramNodeKind {
    Acp,
    Llm,
    Decide,
    Exec,
    Http,
    Mcp,
    Human,
    Outcome,
    Stopped,
    Step,
}

impl DiagramNodeKind {
    pub const fn role_label(self) -> &'static str {
        match self {
            Self::Acp => "Coding Agent",
            Self::Llm => "LLM",
            Self::Decide => "Decision",
            Self::Exec => "Shell / Exec",
            Self::Http => "HTTP / API",
            Self::Mcp => "MCP Tool",
            Self::Human => "Human",
            Self::Outcome => "Done",
            Self::Stopped => "Stopped",
            Self::Step => "Step",
        }
    }
}

/// A single positioned node in a [`SimplifiedGraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimplifiedNode {
    pub id: String,
    pub label: String,
    pub kind: DiagramNodeKind,
    pub role_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_label: Option<String>,
    pub is_initial: bool,
    pub is_final: bool,
    pub rank: usize,
    pub lane: f64,
}

/// A directed edge between two nodes in a [`SimplifiedGraph`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimplifiedEdge {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub is_loop_back: bool,
    pub is_human: bool,
}

/// Visual grouping box for sibling branches of a `parallel_state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParallelGroupBox {
    pub id: String,
    pub label: String,
    pub member_ids: Vec<String>,
    pub rank: usize,
    pub min_lane: f64,
    pub max_lane: f64,
}

/// Raw vs simplified graph metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagramStats {
    pub raw_nodes: usize,
    pub raw_edges: usize,
    pub simplified_nodes: usize,
    pub simplified_edges: usize,
}

/// Simplified, layout-annotated statechart graph suitable for Constellation/Mini rendering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimplifiedGraph {
    pub workflow_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub nodes: Vec<SimplifiedNode>,
    pub edges: Vec<SimplifiedEdge>,
    pub parallel_groups: Vec<ParallelGroupBox>,
    pub stats: DiagramStats,
}

fn is_noise_terminal(id: &str) -> bool {
    matches!(
        id.to_ascii_lowercase().as_str(),
        "failed" | "error" | "aborted" | "cancelled" | "canceled" | "timed_out" | "timeout_failed"
    )
}

fn is_noise_event(event: &str) -> bool {
    matches!(
        event.to_ascii_uppercase().as_str(),
        "ABORT" | "CANCEL" | "TIMEOUT" | "ERROR"
    )
}

fn is_stopped_name(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.contains("abort")
        || lower.contains("cancel")
        || lower.contains("stop")
        || lower.contains("fail")
        || lower.contains("error")
        || lower.contains("timeout")
}

/// Returns `true` when any active state leaf represents an error-terminal outcome
/// (`failed`, `error`, `aborted`, `timed_out`, `timeout_failed`).
///
/// Explicitly excludes `cancelled` / `canceled`, which map to the cancelled status rather than
/// an error failure.
pub fn is_error_terminal_state(active_states: &[String]) -> bool {
    active_states.iter().any(|state| {
        let leaf = state.rsplit('.').next().unwrap_or(state);
        matches!(
            leaf.to_ascii_lowercase().as_str(),
            "failed" | "error" | "aborted" | "timed_out" | "timeout_failed"
        )
    })
}

/// Returns `true` when an event name represents a destructive or cancellation action.
pub fn is_danger_event(event_name: &str) -> bool {
    let upper = event_name.to_ascii_uppercase();
    upper.contains("ABORT")
        || upper.contains("CANCEL")
        || upper.contains("DELETE")
        || upper.contains("REJECT")
        || upper.contains("KILL")
}

/// Converts `APPROVE_RELEASE` -> `Approve release` (sentence case, preserving acronyms).
pub fn humanize_event(raw: &str) -> String {
    let words: Vec<&str> = raw
        .split(['_', '-'])
        .filter(|part| !part.is_empty())
        .collect();
    if words.is_empty() {
        return raw.to_owned();
    }
    words
        .into_iter()
        .enumerate()
        .map(|(idx, part)| {
            let lower = part.to_ascii_lowercase();
            match lower.as_str() {
                "pr" => "PR".to_owned(),
                "sql" => "SQL".to_owned(),
                "rag" => "RAG".to_owned(),
                "llm" => "LLM".to_owned(),
                "acp" => "ACP".to_owned(),
                "mcp" => "MCP".to_owned(),
                "api" => "API".to_owned(),
                "http" => "HTTP".to_owned(),
                "id" => "ID".to_owned(),
                "url" => "URL".to_owned(),
                _ if idx == 0 => {
                    let mut chars = lower.chars();
                    match chars.next() {
                        Some(first) => {
                            let mut s = first.to_uppercase().to_string();
                            s.push_str(chars.as_str());
                            s
                        }
                        None => String::new(),
                    }
                }
                _ => lower,
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Converts a `snake_case` or `UPPER_SNAKE_CASE` identifier into a readable label.
pub fn humanize_identifier(id: &str) -> String {
    let leaf = id.rsplit('.').next().unwrap_or(id);
    leaf.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let lower = part.to_ascii_lowercase();
            match lower.as_str() {
                "pr" => "PR".to_owned(),
                "sql" => "SQL".to_owned(),
                "rag" => "RAG".to_owned(),
                "llm" => "LLM".to_owned(),
                "acp" => "ACP".to_owned(),
                "mcp" => "MCP".to_owned(),
                "api" => "API".to_owned(),
                "http" => "HTTP".to_owned(),
                "id" => "ID".to_owned(),
                "url" => "URL".to_owned(),
                _ => {
                    let mut chars = lower.chars();
                    match chars.next() {
                        Some(first) => {
                            let mut s = first.to_uppercase().to_string();
                            s.push_str(chars.as_str());
                            s
                        }
                        None => String::new(),
                    }
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn classify_body(body: &ActiveStateBody) -> DiagramNodeKind {
    if let Some(inv) = body.invoke.first() {
        match inv.service_ref() {
            ServiceRef::Builtin(BuiltinService::Acp) => return DiagramNodeKind::Acp,
            ServiceRef::Builtin(BuiltinService::Llm) => return DiagramNodeKind::Llm,
            ServiceRef::Builtin(BuiltinService::Decide) => return DiagramNodeKind::Decide,
            ServiceRef::Builtin(BuiltinService::Exec) => return DiagramNodeKind::Exec,
            ServiceRef::Builtin(BuiltinService::Http) => return DiagramNodeKind::Http,
            ServiceRef::Builtin(BuiltinService::Mcp) => return DiagramNodeKind::Mcp,
            ServiceRef::Builtin(
                BuiltinService::Batch | BuiltinService::Statechart | BuiltinService::Clock,
            )
            | ServiceRef::Custom(_) => return DiagramNodeKind::Step,
        }
    }
    let has_human_event = body
        .on
        .iter()
        .any(|t| !t.is_forbidden() && !is_noise_event(&t.event));
    if has_human_event {
        DiagramNodeKind::Human
    } else {
        DiagramNodeKind::Step
    }
}

struct LeafInfo {
    id: String,
    kind: DiagramNodeKind,
    description: Option<String>,
    is_final: bool,
    parallel_group: Option<String>,
    parallel_label: Option<String>,
}

struct RawEdgeCandidate {
    from: String,
    to: String,
    label: Option<String>,
    is_human: bool,
}

fn collect_entry_leaves(
    states: &IndexMap<StateId, StateNodeDef>,
    target: &StateId,
    out: &mut Vec<String>,
    visited: &mut HashSet<String>,
) {
    if !visited.insert(target.as_str().to_owned()) {
        return;
    }
    if let Some(node) = find_state_by_id(states, target.as_str()) {
        match &node.kind {
            StateKind::Atomic(_) | StateKind::Final { .. } => {
                out.push(target.as_str().to_owned());
            }
            StateKind::Compound { initial, .. } => {
                collect_entry_leaves(states, initial, out, visited);
            }
            StateKind::Parallel {
                states: regions, ..
            } => {
                for (region_id, region_node) in regions {
                    match &region_node.kind {
                        StateKind::Compound { initial, .. } => {
                            collect_entry_leaves(states, initial, out, visited);
                        }
                        StateKind::Atomic(_) | StateKind::Final { .. } => {
                            out.push(region_id.as_str().to_owned());
                        }
                        _ => {}
                    }
                }
            }
            StateKind::History { default_target, .. } => {
                if let Some(def) = default_target {
                    collect_entry_leaves(states, def, out, visited);
                }
            }
        }
    }
}

/// Recursively finds a [`StateNodeDef`] anywhere in a state map by its [`StateId`].
pub fn find_state_by_id<'a>(
    states: &'a IndexMap<StateId, StateNodeDef>,
    id: &str,
) -> Option<&'a StateNodeDef> {
    if let Some(node) = states.get(&StateId::new(id)) {
        return Some(node);
    }
    for node in states.values() {
        if let Some(kids) = node.children()
            && let Some(found) = find_state_by_id(kids, id)
        {
            return Some(found);
        }
    }
    None
}

fn collect_leaves_and_edges(
    root_states: &IndexMap<StateId, StateNodeDef>,
    states: &IndexMap<StateId, StateNodeDef>,
    parallel_ctx: Option<(&str, &str)>,
    leaves: &mut IndexMap<String, LeafInfo>,
    raw_edges: &mut Vec<RawEdgeCandidate>,
    raw_node_count: &mut usize,
) {
    for (sid, node) in states {
        let id_str = sid.as_str();
        *raw_node_count += 1;
        match &node.kind {
            StateKind::History { .. } => {}
            StateKind::Final { .. } => {
                let kind = if is_stopped_name(id_str) {
                    DiagramNodeKind::Stopped
                } else {
                    DiagramNodeKind::Outcome
                };
                leaves.insert(
                    id_str.to_owned(),
                    LeafInfo {
                        id: id_str.to_owned(),
                        kind,
                        description: node.description.clone(),
                        is_final: true,
                        parallel_group: parallel_ctx.map(|(g, _)| g.to_owned()),
                        parallel_label: parallel_ctx.map(|(_, l)| l.to_owned()),
                    },
                );
            }
            StateKind::Atomic(body) => {
                let kind = classify_body(body);
                leaves.insert(
                    id_str.to_owned(),
                    LeafInfo {
                        id: id_str.to_owned(),
                        kind,
                        description: node.description.clone(),
                        is_final: false,
                        parallel_group: parallel_ctx.map(|(g, _)| g.to_owned()),
                        parallel_label: parallel_ctx.map(|(_, l)| l.to_owned()),
                    },
                );
                collect_body_edges(root_states, id_str, body, raw_edges);
            }
            StateKind::Compound {
                states: kids,
                body,
                on_done,
                ..
            } => {
                collect_leaves_and_edges(
                    root_states,
                    kids,
                    parallel_ctx,
                    leaves,
                    raw_edges,
                    raw_node_count,
                );
                // Attach compound-level on_done / body transitions from its final/leaf descendants
                let final_children: Vec<String> = kids
                    .iter()
                    .filter(|(_, k)| matches!(k.kind, StateKind::Final { .. }))
                    .map(|(k_id, _)| k_id.as_str().to_owned())
                    .collect();
                for fc in &final_children {
                    collect_outcomes(root_states, fc, on_done, None, false, raw_edges);
                }
                let non_final_children: Vec<String> = kids
                    .iter()
                    .filter(|(_, k)| matches!(k.kind, StateKind::Atomic(_)))
                    .map(|(k_id, _)| k_id.as_str().to_owned())
                    .collect();
                for ch in &non_final_children {
                    collect_body_edges(root_states, ch, body, raw_edges);
                }
            }
            StateKind::Parallel {
                states: regions,
                body,
                on_done,
            } => {
                let group_label = humanize_identifier(id_str);
                collect_leaves_and_edges(
                    root_states,
                    regions,
                    Some((id_str, group_label.as_str())),
                    leaves,
                    raw_edges,
                    raw_node_count,
                );
                // Connect parallel region leaves to on_done targets
                let member_leaves: Vec<String> = leaves
                    .values()
                    .filter(|l| l.parallel_group.as_deref() == Some(id_str) && !l.is_final)
                    .map(|l| l.id.clone())
                    .collect();
                for ml in &member_leaves {
                    collect_outcomes(root_states, ml, on_done, None, false, raw_edges);
                    collect_body_edges(root_states, ml, body, raw_edges);
                }
            }
        }
    }
}

fn collect_outcomes(
    root_states: &IndexMap<StateId, StateNodeDef>,
    from_id: &str,
    outcomes: &[OutcomeDef],
    label: Option<String>,
    is_human: bool,
    raw_edges: &mut Vec<RawEdgeCandidate>,
) {
    for outcome in outcomes {
        for target in &outcome.targets {
            let mut targets = Vec::new();
            collect_entry_leaves(root_states, target, &mut targets, &mut HashSet::new());
            for leaf_target in targets {
                if leaf_target != from_id {
                    raw_edges.push(RawEdgeCandidate {
                        from: from_id.to_owned(),
                        to: leaf_target,
                        label: label.clone(),
                        is_human,
                    });
                }
            }
        }
    }
}

fn collect_body_edges(
    root_states: &IndexMap<StateId, StateNodeDef>,
    from_id: &str,
    body: &ActiveStateBody,
    raw_edges: &mut Vec<RawEdgeCandidate>,
) {
    for tr in &body.on {
        if tr.is_forbidden() || is_noise_event(&tr.event) {
            continue;
        }
        let label = Some(humanize_identifier(&tr.event));
        for target in tr.all_targets() {
            let mut targets = Vec::new();
            collect_entry_leaves(root_states, target, &mut targets, &mut HashSet::new());
            for leaf_target in targets {
                if leaf_target != from_id {
                    raw_edges.push(RawEdgeCandidate {
                        from: from_id.to_owned(),
                        to: leaf_target,
                        label: label.clone(),
                        is_human: true,
                    });
                }
            }
        }
    }
    collect_outcomes(root_states, from_id, &body.always, None, false, raw_edges);
    for after in &body.after {
        let lbl = match &after.delay {
            DelayRef::FixedMs(ms) => {
                if *ms >= 60_000 && ms % 60_000 == 0 {
                    Some(format!("after {}m", ms / 60_000))
                } else if *ms >= 1_000 && ms % 1_000 == 0 {
                    Some(format!("after {}s", ms / 1_000))
                } else {
                    Some(format!("after {ms}ms"))
                }
            }
            DelayRef::Named(name) => Some(format!("after {name}")),
            DelayRef::StarlarkSlot(_) => Some("after timer".to_owned()),
        };
        collect_outcomes(
            root_states,
            from_id,
            &after.outcomes,
            lbl,
            false,
            raw_edges,
        );
    }
    for inv in &body.invoke {
        collect_outcomes(root_states, from_id, &inv.on_done, None, false, raw_edges);
        collect_outcomes(
            root_states,
            from_id,
            &inv.on_error,
            Some("error".to_owned()),
            false,
            raw_edges,
        );
    }
}

/// Derives a simplified, layout-annotated [`SimplifiedGraph`] directly from a [`MachineDef`] IR.
pub fn simplify_machine(ir: &MachineDef) -> SimplifiedGraph {
    let mut leaves: IndexMap<String, LeafInfo> = IndexMap::new();
    let mut raw_edges: Vec<RawEdgeCandidate> = Vec::new();
    let mut raw_node_count = 0usize;

    collect_leaves_and_edges(
        &ir.states,
        &ir.states,
        None,
        &mut leaves,
        &mut raw_edges,
        &mut raw_node_count,
    );
    let raw_edge_count = raw_edges.len();

    // Prune noise error/cancel/timeout final states unless they are the only final states.
    let non_noise_final_exists = leaves
        .values()
        .any(|l| l.is_final && !is_noise_terminal(&l.id));
    let kept_ids: HashSet<String> = leaves
        .values()
        .filter(|l| !(l.is_final && non_noise_final_exists && is_noise_terminal(&l.id)))
        .map(|l| l.id.clone())
        .collect();

    // Determine initial leaf state(s).
    let mut initial_leaves = Vec::new();
    collect_entry_leaves(
        &ir.states,
        &ir.initial,
        &mut initial_leaves,
        &mut HashSet::new(),
    );
    let initial_set: HashSet<String> = initial_leaves
        .into_iter()
        .filter(|id| kept_ids.contains(id))
        .collect();

    // Deduplicate edges between kept nodes (prefer human / labeled edges).
    let mut edge_map: IndexMap<(String, String), RawEdgeCandidate> = IndexMap::new();
    for edge in raw_edges {
        if !kept_ids.contains(&edge.from) || !kept_ids.contains(&edge.to) {
            continue;
        }
        let key = (edge.from.clone(), edge.to.clone());
        match edge_map.get_mut(&key) {
            Some(existing) => {
                if edge.is_human && !existing.is_human {
                    existing.is_human = true;
                    existing.label = edge.label;
                } else if existing.label.is_none() && edge.label.is_some() {
                    existing.label = edge.label;
                }
            }
            None => {
                edge_map.insert(key, edge);
            }
        }
    }

    // Build adjacency list and assign BFS ranks from initial leaves.
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in edge_map.values() {
        adj.entry(edge.from.as_str())
            .or_default()
            .push(edge.to.as_str());
    }

    let mut ranks: HashMap<String, usize> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for init in leaves.keys().filter(|id| initial_set.contains(*id)) {
        ranks.insert(init.clone(), 0);
        queue.push_back(init.clone());
    }
    if queue.is_empty()
        && let Some(first) = leaves.keys().find(|id| kept_ids.contains(*id))
    {
        ranks.insert(first.clone(), 0);
        queue.push_back(first.clone());
    }

    while let Some(curr) = queue.pop_front() {
        let curr_rank = ranks[&curr];
        if let Some(neighbors) = adj.get(curr.as_str()) {
            for &next in neighbors {
                if !ranks.contains_key(next) {
                    ranks.insert(next.to_owned(), curr_rank + 1);
                    queue.push_back(next.to_owned());
                }
            }
        }
    }

    // Assign any disconnected kept nodes to max_rank + 1.
    let max_rank = ranks.values().copied().max().unwrap_or(0);
    for id in leaves.keys() {
        if kept_ids.contains(id) && !ranks.contains_key(id) {
            ranks.insert(id.clone(), max_rank + 1);
        }
    }

    // Align parallel group members onto the same rank (their minimum rank).
    let mut group_min_rank: HashMap<String, usize> = HashMap::new();
    for leaf in leaves.values() {
        if kept_ids.contains(&leaf.id)
            && let Some(ref pg) = leaf.parallel_group
        {
            let r = ranks.get(&leaf.id).copied().unwrap_or(0);
            group_min_rank
                .entry(pg.clone())
                .and_modify(|cur| *cur = (*cur).min(r))
                .or_insert(r);
        }
    }
    for leaf in leaves.values() {
        if kept_ids.contains(&leaf.id)
            && let Some(ref pg) = leaf.parallel_group
            && let Some(&gr) = group_min_rank.get(pg)
        {
            ranks.insert(leaf.id.clone(), gr);
        }
    }

    // Group kept nodes by rank to assign centered lane coordinates (-1.0, 0.0, 1.0, ...).
    let mut by_rank: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for id in leaves.keys() {
        if kept_ids.contains(id) {
            let r = ranks.get(id).copied().unwrap_or(0);
            by_rank.entry(r).or_default().push(id.clone());
        }
    }

    let mut lanes: HashMap<String, f64> = HashMap::new();
    for ids in by_rank.values() {
        let count = ids.len();
        let center = (count.saturating_sub(1)) as f64 / 2.0;
        for (idx, id) in ids.iter().enumerate() {
            lanes.insert(id.clone(), idx as f64 - center);
        }
    }

    // Build SimplifiedNodes.
    let nodes: Vec<SimplifiedNode> = leaves
        .values()
        .filter(|l| kept_ids.contains(&l.id))
        .map(|l| SimplifiedNode {
            id: l.id.clone(),
            label: humanize_identifier(&l.id),
            kind: l.kind,
            role_label: l.kind.role_label().to_owned(),
            description: l.description.clone(),
            parallel_group: l.parallel_group.clone(),
            parallel_label: l.parallel_label.clone(),
            is_initial: initial_set.contains(&l.id),
            is_final: l.is_final,
            rank: ranks.get(&l.id).copied().unwrap_or(0),
            lane: lanes.get(&l.id).copied().unwrap_or(0.0),
        })
        .collect();

    // Build SimplifiedEdges with loop-back detection.
    let edges: Vec<SimplifiedEdge> = edge_map
        .into_values()
        .map(|e| {
            let from_rank = ranks.get(&e.from).copied().unwrap_or(0);
            let to_rank = ranks.get(&e.to).copied().unwrap_or(0);
            SimplifiedEdge {
                from: e.from,
                to: e.to,
                label: e.label,
                is_loop_back: to_rank <= from_rank,
                is_human: e.is_human,
            }
        })
        .collect();

    // Build ParallelGroupBoxes.
    let mut pg_members: IndexMap<String, (String, Vec<String>, usize, f64, f64)> = IndexMap::new();
    for node in &nodes {
        if let Some(ref pg_id) = node.parallel_group {
            let label = node
                .parallel_label
                .clone()
                .unwrap_or_else(|| humanize_identifier(pg_id));
            pg_members
                .entry(pg_id.clone())
                .and_modify(|(_, members, rank, min_l, max_l)| {
                    members.push(node.id.clone());
                    *rank = (*rank).min(node.rank);
                    *min_l = min_l.min(node.lane);
                    *max_l = max_l.max(node.lane);
                })
                .or_insert_with(|| {
                    (
                        label,
                        vec![node.id.clone()],
                        node.rank,
                        node.lane,
                        node.lane,
                    )
                });
        }
    }
    let parallel_groups: Vec<ParallelGroupBox> = pg_members
        .into_iter()
        .filter(|(_, (_, members, _, _, _))| members.len() > 1)
        .map(
            |(id, (label, member_ids, rank, min_lane, max_lane))| ParallelGroupBox {
                id,
                label,
                member_ids,
                rank,
                min_lane,
                max_lane,
            },
        )
        .collect();

    let stats = DiagramStats {
        raw_nodes: raw_node_count,
        raw_edges: raw_edge_count,
        simplified_nodes: nodes.len(),
        simplified_edges: edges.len(),
    };

    SimplifiedGraph {
        workflow_id: ir.id.clone(),
        title: humanize_identifier(&ir.id),
        description: ir.description.clone(),
        nodes,
        edges,
        parallel_groups,
        stats,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EffectSpec, InvokeDef, MachineSchema, MachineSpans, OutcomeDef, TransitionDef,
        TransitionKind, ValueExpr,
    };
    use serde_json::json;

    #[test]
    fn simplify_machine_classifies_invokes_human_loopback_and_prunes_noise() {
        let mut states = IndexMap::new();

        // 1. fetch_commits (@starness/http)
        let mut fetch_body = ActiveStateBody::default();
        fetch_body.invoke.push(InvokeDef {
            id: None,
            effect: EffectSpec::Http {
                request: ValueExpr::Literal(json!({"method": "GET", "url": "https://api.github.com"})),
            },
            on_done: vec![OutcomeDef {
                targets: vec![StateId::new("draft_notes")],
                guard: None,
                actions: vec![],
                assign: None,
                reenter: false,
                description: None,
                span: None,
            }],
            on_error: vec![OutcomeDef {
                targets: vec![StateId::new("failed")],
                guard: None,
                actions: vec![],
                assign: None,
                reenter: false,
                description: None,
                span: None,
            }],
            auto_forward: false,
            branch_name: None,
            span: None,
        });
        states.insert(
            StateId::new("fetch_commits"),
            StateNodeDef {
                kind: StateKind::Atomic(fetch_body),
                tags: vec![],
                meta: None,
                description: Some("Fetch recent git commits".to_owned()),
                span: None,
            },
        );

        // 2. draft_notes (@starness/llm)
        let mut draft_body = ActiveStateBody::default();
        draft_body.invoke.push(InvokeDef {
            id: None,
            effect: EffectSpec::Llm {
                model: ValueExpr::Literal(json!("openai::gpt-4o-mini")),
                prompt: ValueExpr::Literal(json!("Draft notes")),
                messages: ValueExpr::null(),
                system: ValueExpr::null(),
                system_cache: ValueExpr::null(),
                context: ValueExpr::null(),
                schema: ValueExpr::null(),
                tools: ValueExpr::null(),
                tool_choice: ValueExpr::null(),
                stream: true,
                timeout_ms: None,
            },
            on_done: vec![OutcomeDef {
                targets: vec![StateId::new("review_release")],
                guard: None,
                actions: vec![],
                assign: None,
                reenter: false,
                description: None,
                span: None,
            }],
            on_error: vec![],
            auto_forward: false,
            branch_name: None,
            span: None,
        });
        states.insert(
            StateId::new("draft_notes"),
            StateNodeDef {
                kind: StateKind::Atomic(draft_body),
                tags: vec![],
                meta: None,
                description: None,
                span: None,
            },
        );

        // 3. review_release (human) -> APPROVE_RELEASE -> deployed, REDRAFT -> draft_notes (loop back)
        let mut review_body = ActiveStateBody::default();
        review_body.on.push(TransitionDef {
            event: "APPROVE_RELEASE".to_owned(),
            kind: TransitionKind::Transition {
                targets: vec![StateId::new("deployed")],
                guard: None,
                actions: vec![],
                assign: None,
                reenter: false,
            },
            description: None,
            span: None,
        });
        review_body.on.push(TransitionDef {
            event: "REDRAFT".to_owned(),
            kind: TransitionKind::Transition {
                targets: vec![StateId::new("draft_notes")],
                guard: None,
                actions: vec![],
                assign: None,
                reenter: false,
            },
            description: None,
            span: None,
        });
        review_body.on.push(TransitionDef {
            event: "ABORT".to_owned(),
            kind: TransitionKind::Transition {
                targets: vec![StateId::new("failed")],
                guard: None,
                actions: vec![],
                assign: None,
                reenter: false,
            },
            description: None,
            span: None,
        });
        states.insert(
            StateId::new("review_release"),
            StateNodeDef {
                kind: StateKind::Atomic(review_body),
                tags: vec![],
                meta: None,
                description: Some("Review generated release notes".to_owned()),
                span: None,
            },
        );

        // 4. deployed (final) & failed (noise final)
        states.insert(StateId::new("deployed"), StateNodeDef::final_state());
        states.insert(StateId::new("failed"), StateNodeDef::final_state());

        let ir = MachineDef {
            id: "release_approval".to_owned(),
            initial: StateId::new("fetch_commits"),
            context: json!({}),
            states,
            output: None,
            description: Some("Draft, approve, and deploy".to_owned()),
            budget: None,
            schema: MachineSchema::default(),
            span: None,
            spans: MachineSpans::default(),
        };

        let graph = simplify_machine(&ir);
        assert_eq!(graph.workflow_id, "release_approval");
        assert_eq!(graph.title, "Release Approval");
        // Noise `failed` terminal is pruned because `deployed` exists.
        assert_eq!(graph.nodes.len(), 4);
        assert!(graph.nodes.iter().all(|n| n.id != "failed"));

        let by_id: HashMap<&str, &SimplifiedNode> =
            graph.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        assert_eq!(by_id["fetch_commits"].kind, DiagramNodeKind::Http);
        assert!(by_id["fetch_commits"].is_initial);
        assert_eq!(by_id["fetch_commits"].rank, 0);
        assert_eq!(by_id["draft_notes"].kind, DiagramNodeKind::Llm);
        assert_eq!(by_id["draft_notes"].rank, 1);
        assert_eq!(by_id["review_release"].kind, DiagramNodeKind::Human);
        assert_eq!(by_id["review_release"].rank, 2);
        assert_eq!(by_id["deployed"].kind, DiagramNodeKind::Outcome);
        assert!(by_id["deployed"].is_final);
        assert_eq!(by_id["deployed"].rank, 3);

        // REDRAFT edge is a loop-back human edge.
        let redraft = graph
            .edges
            .iter()
            .find(|e| e.from == "review_release" && e.to == "draft_notes")
            .expect("redraft edge");
        assert!(redraft.is_loop_back);
        assert!(redraft.is_human);
        assert_eq!(redraft.label.as_deref(), Some("Redraft"));

        // Serde round-trip works cleanly.
        let encoded = serde_json::to_string(&graph).expect("serialize");
        let decoded: SimplifiedGraph = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, graph);
    }

    #[test]
    fn error_terminal_and_event_helpers_match_web_ui_semantics() {
        assert!(is_error_terminal_state(&["failed".to_owned()]));
        assert!(is_error_terminal_state(&["flow.timed_out".to_owned()]));
        assert!(is_error_terminal_state(&["ABORTED".to_owned()]));
        assert!(!is_error_terminal_state(&["cancelled".to_owned()]));
        assert!(!is_error_terminal_state(&["canceled".to_owned()]));
        assert!(!is_error_terminal_state(&["completed".to_owned()]));

        assert_eq!(humanize_event("APPROVE_RELEASE"), "Approve release");
        assert_eq!(humanize_event("REVIEW_PR_URL"), "Review PR URL");
        assert!(is_danger_event("REJECT_DRAFT"));
        assert!(is_danger_event("CANCEL"));
        assert!(!is_danger_event("APPROVE"));
    }
}
