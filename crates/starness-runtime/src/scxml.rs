//! W3C SCXML 1.0 XML exporter for [`starness_ir::MachineDef`].
//!
//! Produces deterministic, properly escaped SCXML 1.0 documents covering atomic,
//! compound, parallel, final (`<donedata>`), shallow/deep `<history>`, `<onentry>`,
//! `<onexit>`, `<transition>` (including multi-target space-separated targets,
//! wildcard/prefix events, `always`, `after`, `on_done`, and `forbid`), `<raise>`,
//! `<send>`, `<cancel>`, `<log>`, `<assign>`, and `<invoke>`.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use quick_xml::Writer;
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use serde_json::Value;
use starness_ir::{
    ActionDef, DelayRef, EmitPayload, FinalOutput, GuardRef, InvokeDef, MachineDef, OutcomeDef,
    SendTarget, StateId, StateKind, StateNodeDef, TransitionDef, TransitionKind,
};

type XmlWriter = Writer<Vec<u8>>;

/// Exports a [`MachineDef`] into a deterministic W3C SCXML 1.0 XML document.
pub fn to_scxml(ir: &MachineDef) -> String {
    let mut writer = Writer::new_with_indent(Vec::new(), b' ', 2);
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))
        .expect("in-memory XML write");

    let mut root = BytesStart::new("scxml");
    root.push_attribute(("xmlns", "http://www.w3.org/2005/07/scxml"));
    root.push_attribute(("version", "1.0"));
    root.push_attribute(("name", ir.id.as_str()));
    root.push_attribute(("initial", ir.initial.as_str()));
    writer
        .write_event(Event::Start(root))
        .expect("in-memory XML write");

    if let Value::Object(map) = &ir.context
        && !map.is_empty()
    {
        writer
            .write_event(Event::Start(BytesStart::new("datamodel")))
            .expect("in-memory XML write");
        let sorted: BTreeMap<&str, &Value> =
            map.iter().map(|(k, v)| (k.as_str(), v)).collect();
        for (k, v) in sorted {
            let expr = serde_json::to_string(v).unwrap_or_else(|_| "null".to_owned());
            let mut data = BytesStart::new("data");
            data.push_attribute(("id", k));
            data.push_attribute(("expr", expr.as_str()));
            writer
                .write_event(Event::Empty(data))
                .expect("in-memory XML write");
        }
        writer
            .write_event(Event::End(BytesEnd::new("datamodel")))
            .expect("in-memory XML write");
    }

    write_states(&ir.states, &mut writer);
    writer
        .write_event(Event::End(BytesEnd::new("scxml")))
        .expect("in-memory XML write");

    let mut out = String::from_utf8(writer.into_inner()).expect("valid UTF-8 XML");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn write_states(states: &IndexMap<StateId, StateNodeDef>, writer: &mut XmlWriter) {
    for (id, node) in states {
        write_state(id, node, writer);
    }
}

fn write_state(id: &StateId, node: &StateNodeDef, writer: &mut XmlWriter) {
    match &node.kind {
        StateKind::Atomic(body) => {
            let has_body = !body.entry.is_empty()
                || !body.exit.is_empty()
                || !body.on.is_empty()
                || !body.always.is_empty()
                || !body.after.is_empty()
                || !body.invoke.is_empty();
            let mut elem = BytesStart::new("state");
            elem.push_attribute(("id", id.as_str()));
            if !has_body {
                writer
                    .write_event(Event::Empty(elem))
                    .expect("in-memory XML write");
                return;
            }
            writer
                .write_event(Event::Start(elem))
                .expect("in-memory XML write");
            write_active_body(id, body, &[], writer);
            writer
                .write_event(Event::End(BytesEnd::new("state")))
                .expect("in-memory XML write");
        }
        StateKind::Compound {
            initial,
            states,
            body,
            on_done,
        } => {
            let mut elem = BytesStart::new("state");
            elem.push_attribute(("id", id.as_str()));
            elem.push_attribute(("initial", initial.as_str()));
            writer
                .write_event(Event::Start(elem))
                .expect("in-memory XML write");
            write_active_body(id, body, on_done, writer);
            write_states(states, writer);
            writer
                .write_event(Event::End(BytesEnd::new("state")))
                .expect("in-memory XML write");
        }
        StateKind::Parallel {
            states,
            body,
            on_done,
        } => {
            let mut elem = BytesStart::new("parallel");
            elem.push_attribute(("id", id.as_str()));
            writer
                .write_event(Event::Start(elem))
                .expect("in-memory XML write");
            write_active_body(id, body, on_done, writer);
            write_states(states, writer);
            writer
                .write_event(Event::End(BytesEnd::new("parallel")))
                .expect("in-memory XML write");
        }
        StateKind::Final {
            entry,
            exit,
            output,
        } => {
            let has_inner = !entry.is_empty() || !exit.is_empty() || output.is_some();
            let mut elem = BytesStart::new("final");
            elem.push_attribute(("id", id.as_str()));
            if !has_inner {
                writer
                    .write_event(Event::Empty(elem))
                    .expect("in-memory XML write");
                return;
            }
            writer
                .write_event(Event::Start(elem))
                .expect("in-memory XML write");
            if !entry.is_empty() {
                write_onentry(entry, &[], id, writer);
            }
            if !exit.is_empty() {
                write_onexit(exit, &[], id, writer);
            }
            if let Some(final_out) = output {
                write_donedata(final_out, writer);
            }
            writer
                .write_event(Event::End(BytesEnd::new("final")))
                .expect("in-memory XML write");
        }
        StateKind::History {
            deep,
            default_target,
        } => {
            let kind = if *deep { "deep" } else { "shallow" };
            let mut elem = BytesStart::new("history");
            elem.push_attribute(("id", id.as_str()));
            elem.push_attribute(("type", kind));
            match default_target {
                Some(target) => {
                    writer
                        .write_event(Event::Start(elem))
                        .expect("in-memory XML write");
                    let mut tr = BytesStart::new("transition");
                    tr.push_attribute(("target", target.as_str()));
                    writer
                        .write_event(Event::Empty(tr))
                        .expect("in-memory XML write");
                    writer
                        .write_event(Event::End(BytesEnd::new("history")))
                        .expect("in-memory XML write");
                }
                None => {
                    writer
                        .write_event(Event::Empty(elem))
                        .expect("in-memory XML write");
                }
            }
        }
    }
}

fn write_active_body(
    state_id: &StateId,
    body: &starness_ir::ActiveStateBody,
    on_done: &[OutcomeDef],
    writer: &mut XmlWriter,
) {
    if !body.entry.is_empty() || !body.after.is_empty() {
        write_onentry(&body.entry, &body.after, state_id, writer);
    }
    if !body.exit.is_empty() || !body.after.is_empty() {
        write_onexit(&body.exit, &body.after, state_id, writer);
    }
    for inv in &body.invoke {
        write_invoke(state_id, inv, writer);
    }
    for outcome in &body.always {
        write_outcome_transition(None, outcome, writer);
    }
    for tr in &body.on {
        write_transition(tr, writer);
    }
    for (idx, after_def) in body.after.iter().enumerate() {
        let ev = after_event_name(state_id, idx, &after_def.delay);
        for outcome in &after_def.outcomes {
            write_outcome_transition(Some(&ev), outcome, writer);
        }
    }
    let done_ev = format!("done.state.{}", state_id.as_str());
    for outcome in on_done {
        write_outcome_transition(Some(&done_ev), outcome, writer);
    }
    for inv in &body.invoke {
        let inv_id = inv
            .id
            .as_deref()
            .unwrap_or_else(|| state_id.as_str());
        let inv_done = format!("done.invoke.{inv_id}");
        for outcome in &inv.on_done {
            write_outcome_transition(Some(&inv_done), outcome, writer);
        }
        let inv_err = format!("error.execution.{inv_id}");
        for outcome in &inv.on_error {
            write_outcome_transition(Some(&inv_err), outcome, writer);
        }
    }
}

fn write_onentry(
    actions: &[ActionDef],
    afters: &[starness_ir::AfterDef],
    state_id: &StateId,
    writer: &mut XmlWriter,
) {
    writer
        .write_event(Event::Start(BytesStart::new("onentry")))
        .expect("in-memory XML write");
    for act in actions {
        write_action(act, writer);
    }
    for (idx, after_def) in afters.iter().enumerate() {
        let send_id = after_send_id(state_id, idx);
        let ev = after_event_name(state_id, idx, &after_def.delay);
        let delay = format_delay(&after_def.delay);
        let mut send = BytesStart::new("send");
        send.push_attribute(("id", send_id.as_str()));
        send.push_attribute(("target", "#_internal"));
        send.push_attribute(("event", ev.as_str()));
        send.push_attribute(("delay", delay.as_str()));
        writer
            .write_event(Event::Empty(send))
            .expect("in-memory XML write");
    }
    writer
        .write_event(Event::End(BytesEnd::new("onentry")))
        .expect("in-memory XML write");
}

fn write_onexit(
    actions: &[ActionDef],
    afters: &[starness_ir::AfterDef],
    state_id: &StateId,
    writer: &mut XmlWriter,
) {
    writer
        .write_event(Event::Start(BytesStart::new("onexit")))
        .expect("in-memory XML write");
    for act in actions {
        write_action(act, writer);
    }
    for (idx, _) in afters.iter().enumerate() {
        let send_id = after_send_id(state_id, idx);
        let mut cancel = BytesStart::new("cancel");
        cancel.push_attribute(("sendid", send_id.as_str()));
        writer
            .write_event(Event::Empty(cancel))
            .expect("in-memory XML write");
    }
    writer
        .write_event(Event::End(BytesEnd::new("onexit")))
        .expect("in-memory XML write");
}

fn write_invoke(state_id: &StateId, inv: &InvokeDef, writer: &mut XmlWriter) {
    let inv_id = inv.id.as_deref().unwrap_or_else(|| state_id.as_str());
    let service = inv.service_ref();
    let src = service.as_service_name();
    let mut elem = BytesStart::new("invoke");
    elem.push_attribute(("id", inv_id));
    elem.push_attribute(("src", src));
    if inv.auto_forward {
        elem.push_attribute(("autoforward", "true"));
    }
    writer
        .write_event(Event::Empty(elem))
        .expect("in-memory XML write");
}

fn write_content(val: &Value, writer: &mut XmlWriter) {
    let json = serde_json::to_string(val).unwrap_or_else(|_| "null".to_owned());
    writer
        .write_event(Event::Start(BytesStart::new("content")))
        .expect("in-memory XML write");
    writer
        .write_event(Event::Text(BytesText::new(&json)))
        .expect("in-memory XML write");
    writer
        .write_event(Event::End(BytesEnd::new("content")))
        .expect("in-memory XML write");
}

fn write_donedata(output: &FinalOutput, writer: &mut XmlWriter) {
    writer
        .write_event(Event::Start(BytesStart::new("donedata")))
        .expect("in-memory XML write");
    match output {
        FinalOutput::Static(val) => {
            write_content(val, writer);
        }
        FinalOutput::DynamicSlot(slot) => {
            let expr = FinalOutput::slot_name(*slot);
            let mut param = BytesStart::new("param");
            param.push_attribute(("name", "output"));
            param.push_attribute(("expr", expr.as_str()));
            writer
                .write_event(Event::Empty(param))
                .expect("in-memory XML write");
        }
    }
    writer
        .write_event(Event::End(BytesEnd::new("donedata")))
        .expect("in-memory XML write");
}

fn write_transition(tr: &TransitionDef, writer: &mut XmlWriter) {
    match &tr.kind {
        TransitionKind::Forbid => {
            let mut elem = BytesStart::new("transition");
            elem.push_attribute(("event", tr.event.as_str()));
            elem.push_attribute(("type", "internal"));
            writer
                .write_event(Event::Empty(elem))
                .expect("in-memory XML write");
        }
        TransitionKind::Transition {
            guard,
            actions,
            assign,
            reenter,
            ..
        } => {
            write_transition_raw(
                Some(&tr.event),
                tr.all_targets(),
                guard.as_ref(),
                assign.as_ref(),
                actions,
                *reenter,
                writer,
            );
        }
    }
}

fn write_outcome_transition(
    event: Option<&str>,
    outcome: &OutcomeDef,
    writer: &mut XmlWriter,
) {
    write_transition_raw(
        event,
        outcome.all_targets(),
        outcome.guard.as_ref(),
        outcome.assign.as_ref(),
        &outcome.actions,
        outcome.reenter,
        writer,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_transition_raw(
    event: Option<&str>,
    targets: &[StateId],
    guard: Option<&GuardRef>,
    assign: Option<&starness_ir::AssignRef>,
    actions: &[ActionDef],
    reenter: bool,
    writer: &mut XmlWriter,
) {
    let mut elem = BytesStart::new("transition");
    if let Some(ev) = event {
        elem.push_attribute(("event", ev));
    }
    let cond = guard.map(format_guard);
    if let Some(ref c) = cond {
        elem.push_attribute(("cond", c.as_str()));
    }
    let joined_targets = if !targets.is_empty() {
        Some(
            targets
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else {
        None
    };
    if let Some(ref t) = joined_targets {
        elem.push_attribute(("target", t.as_str()));
    }
    if reenter {
        elem.push_attribute(("type", "external"));
    }

    let has_body = assign.is_some() || !actions.is_empty();
    if !has_body {
        writer
            .write_event(Event::Empty(elem))
            .expect("in-memory XML write");
        return;
    }
    writer
        .write_event(Event::Start(elem))
        .expect("in-memory XML write");
    if let Some(a) = assign {
        let expr = a.runtime_name();
        let mut assign_el = BytesStart::new("assign");
        assign_el.push_attribute(("location", "context"));
        assign_el.push_attribute(("expr", expr.as_str()));
        writer
            .write_event(Event::Empty(assign_el))
            .expect("in-memory XML write");
    }
    for act in actions {
        write_action(act, writer);
    }
    writer
        .write_event(Event::End(BytesEnd::new("transition")))
        .expect("in-memory XML write");
}

fn write_action(act: &ActionDef, writer: &mut XmlWriter) {
    match act {
        ActionDef::Named(name) => {
            let mut log = BytesStart::new("log");
            log.push_attribute(("label", "action"));
            log.push_attribute(("expr", name.as_str()));
            writer
                .write_event(Event::Empty(log))
                .expect("in-memory XML write");
        }
        ActionDef::Assign(a) => {
            let expr = a.runtime_name();
            let mut assign_el = BytesStart::new("assign");
            assign_el.push_attribute(("location", "context"));
            assign_el.push_attribute(("expr", expr.as_str()));
            writer
                .write_event(Event::Empty(assign_el))
                .expect("in-memory XML write");
        }
        ActionDef::Raise {
            event,
            payload,
            delay,
            id,
        } => {
            if delay.is_none() && payload.is_null() && id.is_none() {
                let mut raise = BytesStart::new("raise");
                raise.push_attribute(("event", event.as_str()));
                writer
                    .write_event(Event::Empty(raise))
                    .expect("in-memory XML write");
            } else {
                let mut send = BytesStart::new("send");
                send.push_attribute(("target", "#_internal"));
                send.push_attribute(("event", event.as_str()));
                if let Some(sid) = id {
                    send.push_attribute(("id", sid.as_str()));
                }
                let delay_str = delay.as_ref().map(format_delay);
                if let Some(ref d) = delay_str {
                    send.push_attribute(("delay", d.as_str()));
                }
                if payload.is_null() {
                    writer
                        .write_event(Event::Empty(send))
                        .expect("in-memory XML write");
                } else {
                    writer
                        .write_event(Event::Start(send))
                        .expect("in-memory XML write");
                    write_content(payload, writer);
                    writer
                        .write_event(Event::End(BytesEnd::new("send")))
                        .expect("in-memory XML write");
                }
            }
        }
        ActionDef::Cancel { send_id } => {
            let mut cancel = BytesStart::new("cancel");
            cancel.push_attribute(("sendid", send_id.as_str()));
            writer
                .write_event(Event::Empty(cancel))
                .expect("in-memory XML write");
        }
        ActionDef::Emit { event, payload } => {
            let mut send = BytesStart::new("send");
            send.push_attribute(("target", "#_external"));
            send.push_attribute(("event", event.as_str()));
            writer
                .write_event(Event::Start(send))
                .expect("in-memory XML write");
            match payload {
                EmitPayload::Static(val) => {
                    write_content(val, writer);
                }
                EmitPayload::DynamicSlot(slot) => {
                    let expr = ActionDef::emit_slot_name(*slot);
                    let mut param = BytesStart::new("param");
                    param.push_attribute(("name", "payload"));
                    param.push_attribute(("expr", expr.as_str()));
                    writer
                        .write_event(Event::Empty(param))
                        .expect("in-memory XML write");
                }
            }
            writer
                .write_event(Event::End(BytesEnd::new("send")))
                .expect("in-memory XML write");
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
            let mut send = BytesStart::new("send");
            send.push_attribute(("target", target_attr.as_str()));
            send.push_attribute(("event", event.as_str()));
            if let Some(sid) = id {
                send.push_attribute(("id", sid.as_str()));
            }
            let delay_str = delay.as_ref().map(format_delay);
            if let Some(ref d) = delay_str {
                send.push_attribute(("delay", d.as_str()));
            }
            if payload.is_null() {
                writer
                    .write_event(Event::Empty(send))
                    .expect("in-memory XML write");
            } else {
                writer
                    .write_event(Event::Start(send))
                    .expect("in-memory XML write");
                write_content(payload, writer);
                writer
                    .write_event(Event::End(BytesEnd::new("send")))
                    .expect("in-memory XML write");
            }
        }
        ActionDef::Log { expr } => {
            let json = serde_json::to_string(expr).unwrap_or_else(|_| "null".to_owned());
            let mut log = BytesStart::new("log");
            log.push_attribute(("expr", json.as_str()));
            writer
                .write_event(Event::Empty(log))
                .expect("in-memory XML write");
        }
        ActionDef::SpawnChild {
            id,
            src,
            auto_forward,
            ..
        } => {
            let mut elem = BytesStart::new("invoke");
            elem.push_attribute(("id", id.as_str()));
            elem.push_attribute(("src", src.as_service_name()));
            if *auto_forward {
                elem.push_attribute(("autoforward", "true"));
            }
            writer
                .write_event(Event::Empty(elem))
                .expect("in-memory XML write");
        }
        ActionDef::StopChild { id } => {
            let mut cancel = BytesStart::new("cancel");
            cancel.push_attribute(("sendid", id.as_str()));
            writer
                .write_event(Event::Empty(cancel))
                .expect("in-memory XML write");
        }
    }
}

fn format_guard(guard: &GuardRef) -> String {
    match guard {
        GuardRef::Named(name) => name.clone(),
        GuardRef::StarlarkSlot(slot) => GuardRef::starlark_slot_name(*slot),
        GuardRef::StateIn(state_id) => format!("In('{}')", state_id.as_str()),
        GuardRef::ChildFinalState(state_id) => {
            format!("_event.data.output.final_state === '{}'", state_id.as_str())
        }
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
