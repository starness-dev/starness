//! W3C SCXML 1.0 XML exporter for [`starness_ir::MachineDef`].
//!
//! Produces deterministic, properly escaped SCXML 1.0 documents covering atomic,
//! compound, parallel, final (`<donedata>`), shallow/deep `<history>`, `<onentry>`,
//! `<onexit>`, `<transition>` (including multi-target space-separated targets,
//! wildcard/prefix events, `always`, `after`, `on_done`, and `forbid`), `<raise>`,
//! `<send>`, `<cancel>`, `<log>`, `<assign>`, and `<invoke>`.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use indexmap::IndexMap;
use serde_json::Value;
use starness_ir::{
    ActionDef, DelayRef, EmitPayload, FinalOutput, GuardRef, InvokeDef, MachineDef, OutcomeDef,
    SendTarget, StateId, StateKind, StateNodeDef, TransitionDef, TransitionKind,
};

/// Exports a [`MachineDef`] into a deterministic W3C SCXML 1.0 XML document.
pub fn to_scxml(ir: &MachineDef) -> String {
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        out,
        "<scxml xmlns=\"http://www.w3.org/2005/07/scxml\" version=\"1.0\" name=\"{}\" initial=\"{}\">",
        xml_escape(&ir.id),
        xml_escape(ir.initial.as_str()),
    );

    if let Value::Object(map) = &ir.context
        && !map.is_empty()
    {
        out.push_str("  <datamodel>\n");
        let sorted: BTreeMap<&str, &Value> =
            map.iter().map(|(k, v)| (k.as_str(), v)).collect();
        for (k, v) in sorted {
            let expr = serde_json::to_string(v).unwrap_or_else(|_| "null".to_owned());
            let _ = writeln!(
                out,
                "    <data id=\"{}\" expr=\"{}\"/>",
                xml_escape(k),
                xml_escape(&expr),
            );
        }
        out.push_str("  </datamodel>\n");
    }

    write_states(&ir.states, 1, &mut out);
    out.push_str("</scxml>\n");
    out
}

fn write_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_states(states: &IndexMap<StateId, StateNodeDef>, depth: usize, out: &mut String) {
    for (id, node) in states {
        write_state(id, node, depth, out);
    }
}

fn write_state(id: &StateId, node: &StateNodeDef, depth: usize, out: &mut String) {
    match &node.kind {
        StateKind::Atomic(body) => {
            let has_body = !body.entry.is_empty()
                || !body.exit.is_empty()
                || !body.on.is_empty()
                || !body.always.is_empty()
                || !body.after.is_empty()
                || !body.invoke.is_empty();
            write_indent(out, depth);
            if !has_body {
                let _ = writeln!(out, "<state id=\"{}\"/>", xml_escape(id.as_str()));
                return;
            }
            let _ = writeln!(out, "<state id=\"{}\">", xml_escape(id.as_str()));
            write_active_body(id, body, &[], depth + 1, out);
            write_indent(out, depth);
            out.push_str("</state>\n");
        }
        StateKind::Compound {
            initial,
            states,
            body,
            on_done,
        } => {
            write_indent(out, depth);
            let _ = writeln!(
                out,
                "<state id=\"{}\" initial=\"{}\">",
                xml_escape(id.as_str()),
                xml_escape(initial.as_str()),
            );
            write_active_body(id, body, on_done, depth + 1, out);
            write_states(states, depth + 1, out);
            write_indent(out, depth);
            out.push_str("</state>\n");
        }
        StateKind::Parallel {
            states,
            body,
            on_done,
        } => {
            write_indent(out, depth);
            let _ = writeln!(out, "<parallel id=\"{}\">", xml_escape(id.as_str()));
            write_active_body(id, body, on_done, depth + 1, out);
            write_states(states, depth + 1, out);
            write_indent(out, depth);
            out.push_str("</parallel>\n");
        }
        StateKind::Final {
            entry,
            exit,
            output,
        } => {
            let has_inner = !entry.is_empty() || !exit.is_empty() || output.is_some();
            write_indent(out, depth);
            if !has_inner {
                let _ = writeln!(out, "<final id=\"{}\"/>", xml_escape(id.as_str()));
                return;
            }
            let _ = writeln!(out, "<final id=\"{}\">", xml_escape(id.as_str()));
            if !entry.is_empty() {
                write_onentry(entry, &[], id, depth + 1, out);
            }
            if !exit.is_empty() {
                write_onexit(exit, &[], id, depth + 1, out);
            }
            if let Some(final_out) = output {
                write_donedata(final_out, depth + 1, out);
            }
            write_indent(out, depth);
            out.push_str("</final>\n");
        }
        StateKind::History {
            deep,
            default_target,
        } => {
            let kind = if *deep { "deep" } else { "shallow" };
            write_indent(out, depth);
            match default_target {
                Some(target) => {
                    let _ = writeln!(
                        out,
                        "<history id=\"{}\" type=\"{kind}\">",
                        xml_escape(id.as_str()),
                    );
                    write_indent(out, depth + 1);
                    let _ = writeln!(
                        out,
                        "<transition target=\"{}\"/>",
                        xml_escape(target.as_str()),
                    );
                    write_indent(out, depth);
                    out.push_str("</history>\n");
                }
                None => {
                    let _ = writeln!(
                        out,
                        "<history id=\"{}\" type=\"{kind}\"/>",
                        xml_escape(id.as_str()),
                    );
                }
            }
        }
    }
}

fn write_active_body(
    state_id: &StateId,
    body: &starness_ir::ActiveStateBody,
    on_done: &[OutcomeDef],
    depth: usize,
    out: &mut String,
) {
    if !body.entry.is_empty() || !body.after.is_empty() {
        write_onentry(&body.entry, &body.after, state_id, depth, out);
    }
    if !body.exit.is_empty() || !body.after.is_empty() {
        write_onexit(&body.exit, &body.after, state_id, depth, out);
    }
    for inv in &body.invoke {
        write_invoke(state_id, inv, depth, out);
    }
    for outcome in &body.always {
        write_outcome_transition(None, outcome, depth, out);
    }
    for tr in &body.on {
        write_transition(tr, depth, out);
    }
    for (idx, after_def) in body.after.iter().enumerate() {
        let ev = after_event_name(state_id, idx, &after_def.delay);
        for outcome in &after_def.outcomes {
            write_outcome_transition(Some(&ev), outcome, depth, out);
        }
    }
    let done_ev = format!("done.state.{}", state_id.as_str());
    for outcome in on_done {
        write_outcome_transition(Some(&done_ev), outcome, depth, out);
    }
    for inv in &body.invoke {
        let inv_id = inv
            .id
            .as_deref()
            .unwrap_or_else(|| state_id.as_str());
        let inv_done = format!("done.invoke.{inv_id}");
        for outcome in &inv.on_done {
            write_outcome_transition(Some(&inv_done), outcome, depth, out);
        }
        let inv_err = format!("error.execution.{inv_id}");
        for outcome in &inv.on_error {
            write_outcome_transition(Some(&inv_err), outcome, depth, out);
        }
    }
}

fn write_onentry(
    actions: &[ActionDef],
    afters: &[starness_ir::AfterDef],
    state_id: &StateId,
    depth: usize,
    out: &mut String,
) {
    write_indent(out, depth);
    out.push_str("<onentry>\n");
    for act in actions {
        write_action(act, depth + 1, out);
    }
    for (idx, after_def) in afters.iter().enumerate() {
        let send_id = after_send_id(state_id, idx);
        let ev = after_event_name(state_id, idx, &after_def.delay);
        let delay = format_delay(&after_def.delay);
        write_indent(out, depth + 1);
        let _ = writeln!(
            out,
            "<send id=\"{}\" target=\"#_internal\" event=\"{}\" delay=\"{}\"/>",
            xml_escape(&send_id),
            xml_escape(&ev),
            xml_escape(&delay),
        );
    }
    write_indent(out, depth);
    out.push_str("</onentry>\n");
}

fn write_onexit(
    actions: &[ActionDef],
    afters: &[starness_ir::AfterDef],
    state_id: &StateId,
    depth: usize,
    out: &mut String,
) {
    write_indent(out, depth);
    out.push_str("<onexit>\n");
    for act in actions {
        write_action(act, depth + 1, out);
    }
    for (idx, _) in afters.iter().enumerate() {
        let send_id = after_send_id(state_id, idx);
        write_indent(out, depth + 1);
        let _ = writeln!(out, "<cancel sendid=\"{}\"/>", xml_escape(&send_id));
    }
    write_indent(out, depth);
    out.push_str("</onexit>\n");
}

fn write_invoke(state_id: &StateId, inv: &InvokeDef, depth: usize, out: &mut String) {
    let inv_id = inv.id.as_deref().unwrap_or_else(|| state_id.as_str());
    let service = inv.service_ref();
    let src = service.as_service_name();
    write_indent(out, depth);
    let mut attrs = format!(
        "id=\"{}\" src=\"{}\"",
        xml_escape(inv_id),
        xml_escape(src),
    );
    if inv.auto_forward {
        attrs.push_str(" autoforward=\"true\"");
    }
    let _ = writeln!(out, "<invoke {attrs}/>");
}

fn write_donedata(output: &FinalOutput, depth: usize, out: &mut String) {
    write_indent(out, depth);
    out.push_str("<donedata>\n");
    write_indent(out, depth + 1);
    match output {
        FinalOutput::Static(val) => {
            let json = serde_json::to_string(val).unwrap_or_else(|_| "null".to_owned());
            let _ = writeln!(out, "<content>{}</content>", xml_escape(&json));
        }
        FinalOutput::DynamicSlot(slot) => {
            let _ = writeln!(
                out,
                "<param name=\"output\" expr=\"{}\"/>",
                xml_escape(&FinalOutput::slot_name(*slot)),
            );
        }
    }
    write_indent(out, depth);
    out.push_str("</donedata>\n");
}

fn write_transition(tr: &TransitionDef, depth: usize, out: &mut String) {
    match &tr.kind {
        TransitionKind::Forbid => {
            write_indent(out, depth);
            let _ = writeln!(
                out,
                "<transition event=\"{}\" type=\"internal\"/>",
                xml_escape(&tr.event),
            );
        }
        TransitionKind::Transition {
            guard,
            actions,
            assign,
            reenter,
            ..
        } => {
            let targets = tr.all_targets();
            write_transition_raw(
                Some(&tr.event),
                &targets,
                guard.as_ref(),
                assign.as_ref(),
                actions,
                *reenter,
                depth,
                out,
            );
        }
    }
}

fn write_outcome_transition(
    event: Option<&str>,
    outcome: &OutcomeDef,
    depth: usize,
    out: &mut String,
) {
    let targets = outcome.all_targets();
    write_transition_raw(
        event,
        &targets,
        outcome.guard.as_ref(),
        outcome.assign.as_ref(),
        &outcome.actions,
        outcome.reenter,
        depth,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_transition_raw(
    event: Option<&str>,
    targets: &[&StateId],
    guard: Option<&GuardRef>,
    assign: Option<&starness_ir::AssignRef>,
    actions: &[ActionDef],
    reenter: bool,
    depth: usize,
    out: &mut String,
) {
    let mut attrs = String::new();
    if let Some(ev) = event {
        let _ = write!(attrs, " event=\"{}\"", xml_escape(ev));
    }
    if let Some(g) = guard {
        let _ = write!(attrs, " cond=\"{}\"", xml_escape(&format_guard(g)));
    }
    if !targets.is_empty() {
        let joined: Vec<&str> = targets.iter().map(|t| t.as_str()).collect();
        let _ = write!(attrs, " target=\"{}\"", xml_escape(&joined.join(" ")));
    }
    if reenter {
        attrs.push_str(" type=\"external\"");
    }

    let has_body = assign.is_some() || !actions.is_empty();
    write_indent(out, depth);
    if !has_body {
        let _ = writeln!(out, "<transition{attrs}/>");
        return;
    }
    let _ = writeln!(out, "<transition{attrs}>");
    if let Some(a) = assign {
        write_indent(out, depth + 1);
        let _ = writeln!(
            out,
            "<assign location=\"context\" expr=\"{}\"/>",
            xml_escape(&a.runtime_name()),
        );
    }
    for act in actions {
        write_action(act, depth + 1, out);
    }
    write_indent(out, depth);
    out.push_str("</transition>\n");
}

fn write_action(act: &ActionDef, depth: usize, out: &mut String) {
    write_indent(out, depth);
    match act {
        ActionDef::Named(name) => {
            let _ = writeln!(out, "<log label=\"action\" expr=\"{}\"/>", xml_escape(name));
        }
        ActionDef::Assign(a) => {
            let _ = writeln!(
                out,
                "<assign location=\"context\" expr=\"{}\"/>",
                xml_escape(&a.runtime_name()),
            );
        }
        ActionDef::Raise {
            event,
            payload,
            delay,
            id,
        } => {
            if delay.is_none() && payload.is_null() && id.is_none() {
                let _ = writeln!(out, "<raise event=\"{}\"/>", xml_escape(event));
            } else {
                let mut attrs = format!("target=\"#_internal\" event=\"{}\"", xml_escape(event));
                if let Some(sid) = id {
                    let _ = write!(attrs, " id=\"{}\"", xml_escape(sid));
                }
                if let Some(d) = delay {
                    let _ = write!(attrs, " delay=\"{}\"", xml_escape(&format_delay(d)));
                }
                if payload.is_null() {
                    let _ = writeln!(out, "<send {attrs}/>");
                } else {
                    let json = serde_json::to_string(payload).unwrap_or_else(|_| "null".to_owned());
                    let _ = writeln!(out, "<send {attrs}>");
                    write_indent(out, depth + 1);
                    let _ = writeln!(out, "<content>{}</content>", xml_escape(&json));
                    write_indent(out, depth);
                    out.push_str("</send>\n");
                }
            }
        }
        ActionDef::Cancel { send_id } => {
            let _ = writeln!(out, "<cancel sendid=\"{}\"/>", xml_escape(send_id));
        }
        ActionDef::Emit { event, payload } => {
            let _ = writeln!(
                out,
                "<send target=\"#_external\" event=\"{}\">",
                xml_escape(event),
            );
            write_indent(out, depth + 1);
            match payload {
                EmitPayload::Static(val) => {
                    let json = serde_json::to_string(val).unwrap_or_else(|_| "null".to_owned());
                    let _ = writeln!(out, "<content>{}</content>", xml_escape(&json));
                }
                EmitPayload::DynamicSlot(slot) => {
                    let _ = writeln!(
                        out,
                        "<param name=\"payload\" expr=\"{}\"/>",
                        xml_escape(&ActionDef::emit_slot_name(*slot)),
                    );
                }
            }
            write_indent(out, depth);
            out.push_str("</send>\n");
        }
        ActionDef::SendTo {
            target,
            event,
            payload,
            delay,
            id,
        } => {
            let target_attr = match target {
                SendTarget::Parent => "#_parent".to_owned(),
                SendTarget::SelfActor => "#_internal".to_owned(),
                SendTarget::Child(cid) => format!("#{cid}"),
            };
            let mut attrs = format!(
                "target=\"{}\" event=\"{}\"",
                xml_escape(&target_attr),
                xml_escape(event),
            );
            if let Some(sid) = id {
                let _ = write!(attrs, " id=\"{}\"", xml_escape(sid));
            }
            if let Some(d) = delay {
                let _ = write!(attrs, " delay=\"{}\"", xml_escape(&format_delay(d)));
            }
            if payload.is_null() {
                let _ = writeln!(out, "<send {attrs}/>");
            } else {
                let json = serde_json::to_string(payload).unwrap_or_else(|_| "null".to_owned());
                let _ = writeln!(out, "<send {attrs}>");
                write_indent(out, depth + 1);
                let _ = writeln!(out, "<content>{}</content>", xml_escape(&json));
                write_indent(out, depth);
                out.push_str("</send>\n");
            }
        }
        ActionDef::Log { expr } => {
            let json = serde_json::to_string(expr).unwrap_or_else(|_| "null".to_owned());
            let _ = writeln!(out, "<log expr=\"{}\"/>", xml_escape(&json));
        }
        ActionDef::SpawnChild {
            id,
            src,
            auto_forward,
            ..
        } => {
            let mut attrs = format!(
                "id=\"{}\" src=\"{}\"",
                xml_escape(id),
                xml_escape(src.as_service_name()),
            );
            if *auto_forward {
                attrs.push_str(" autoforward=\"true\"");
            }
            let _ = writeln!(out, "<invoke {attrs}/>");
        }
        ActionDef::StopChild { id } => {
            let _ = writeln!(out, "<cancel sendid=\"{}\"/>", xml_escape(id));
        }
    }
}

fn format_guard(guard: &GuardRef) -> String {
    match guard {
        GuardRef::Named(name) => name.clone(),
        GuardRef::StarlarkSlot(slot) => GuardRef::starlark_slot_name(*slot),
        GuardRef::StateIn(state_id) => format!("In('{}')", state_id.as_str()),
        GuardRef::AllOf(items) => items
            .iter()
            .map(format_guard)
            .collect::<Vec<_>>()
            .join(" && "),
        GuardRef::AnyOf(items) => items
            .iter()
            .map(format_guard)
            .collect::<Vec<_>>()
            .join(" || "),
        GuardRef::Not(inner) => format!("!({})", format_guard(inner)),
    }
}

fn format_delay(delay: &DelayRef) -> String {
    match delay {
        DelayRef::FixedMs(ms) => format!("{ms}ms"),
        DelayRef::Named(name) => name.clone(),
        DelayRef::StarlarkSlot(slot) => DelayRef::starlark_slot_name(*slot),
    }
}

fn after_send_id(state_id: &StateId, idx: usize) -> String {
    format!("after_{}_{}", state_id.as_str(), idx)
}

fn after_event_name(state_id: &StateId, idx: usize, delay: &DelayRef) -> String {
    format!("after.{}.{}.{}", format_delay(delay), state_id.as_str(), idx)
}

fn xml_escape(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}
