//! Golden and structural tests for W3C SCXML 1.0 XML export (`starness_runtime::to_scxml`).

use std::collections::BTreeMap;

use quick_xml::Reader;
use quick_xml::events::Event;
use starness_runtime::to_scxml;
use starness_starlark::compile_starlark_str;

#[derive(Debug, Clone)]
struct ParsedElement {
    name: String,
    attrs: BTreeMap<String, String>,
    text: String,
}

/// Parses an exported SCXML document with `quick_xml::Reader`, verifying balanced tags,
/// valid XML attributes/entities, and returning every element in document order.
fn parse_well_formed_scxml(xml: &str) -> Vec<ParsedElement> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<String> = Vec::new();
    let mut elements: Vec<ParsedElement> = Vec::new();
    let mut saw_decl = false;

    loop {
        match reader.read_event().expect("SCXML must be well-formed XML") {
            Event::Decl(_) => saw_decl = true,
            Event::Start(e) => {
                let name = String::from_utf8(e.name().as_ref().to_vec()).expect("utf8 tag");
                let mut attrs = BTreeMap::new();
                for attr in e.attributes() {
                    let attr = attr.expect("valid XML attribute");
                    let k = String::from_utf8(attr.key.as_ref().to_vec()).expect("utf8 attr key");
                    let v = attr.unescape_value().expect("valid XML attr escape").into_owned();
                    attrs.insert(k, v);
                }
                stack.push(name.clone());
                elements.push(ParsedElement {
                    name,
                    attrs,
                    text: String::new(),
                });
            }
            Event::Empty(e) => {
                let name = String::from_utf8(e.name().as_ref().to_vec()).expect("utf8 tag");
                let mut attrs = BTreeMap::new();
                for attr in e.attributes() {
                    let attr = attr.expect("valid XML attribute");
                    let k = String::from_utf8(attr.key.as_ref().to_vec()).expect("utf8 attr key");
                    let v = attr.unescape_value().expect("valid XML attr escape").into_owned();
                    attrs.insert(k, v);
                }
                elements.push(ParsedElement {
                    name,
                    attrs,
                    text: String::new(),
                });
            }
            Event::Text(t) => {
                let text = t.unescape().expect("valid XML text escape").into_owned();
                if let Some(last) = elements.last_mut() {
                    last.text.push_str(&text);
                }
            }
            Event::End(e) => {
                let name = String::from_utf8(e.name().as_ref().to_vec()).expect("utf8 tag");
                let expected = stack.pop().expect("balanced closing tag");
                assert_eq!(expected, name, "mismatched XML closing tag");
            }
            Event::Eof => break,
            _ => {}
        }
    }

    assert!(saw_decl, "SCXML must begin with an XML declaration");
    assert!(stack.is_empty(), "unclosed XML tags remain: {stack:?}");
    elements
}

#[test]
fn scxml_export_flat_with_escaping_and_actions() {
    let src = r#"
Ctx = record(label = field(str, "a < b & \"c\""))
S = state_space("idle", "done")
chart = statechart(
    id = "flat_demo",
    initial = S.idle,
    context = Ctx(),
    states = {
        S.idle: state(
            entry = [
                "INIT",
                log_action("hello <world>"),
                raise_event(event = "BOOT"),
                raise_event(event = "DELAYED", delay = 500, id = "d1"),
                cancel_send(id = "d1"),
                send_parent(event = "READY"),
                emit_event(event = "STARTED", payload = {"ok": True}),
            ],
            exit = [assign(lambda ctx, _ev: ctx)],
            on = [
                transition(event = "GO", target = S.done),
                transition(event = "net.*", target = S.done),
                transition(event = "*", target = S.done),
            ],
        ),
        S.done: final_state(output = {"result": "ok"}),
    },
)
"#;
    let compiled = compile_starlark_str("flat_demo.star", src, None).expect("compile");
    let xml = to_scxml(&compiled.ir);
    let elems = parse_well_formed_scxml(&xml);

    assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(xml.ends_with("</scxml>\n"));
    assert!(xml.contains("&lt;"));
    assert!(xml.contains("&amp;"));
    assert!(xml.contains("&quot;"));

    let root = &elems[0];
    assert_eq!(root.name, "scxml");
    assert_eq!(root.attrs.get("xmlns").map(String::as_str), Some("http://www.w3.org/2005/07/scxml"));
    assert_eq!(root.attrs.get("version").map(String::as_str), Some("1.0"));
    assert_eq!(root.attrs.get("name").map(String::as_str), Some("flat_demo"));
    assert_eq!(root.attrs.get("initial").map(String::as_str), Some("idle"));

    assert!(elems.iter().any(|e| {
        e.name == "data"
            && e.attrs.get("id").map(String::as_str) == Some("label")
            && e.attrs.get("expr").map(String::as_str) == Some("\"a < b & \\\"c\\\"\"")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "raise" && e.attrs.get("event").map(String::as_str) == Some("BOOT")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "send"
            && e.attrs.get("target").map(String::as_str) == Some("#_internal")
            && e.attrs.get("event").map(String::as_str) == Some("DELAYED")
            && e.attrs.get("id").map(String::as_str) == Some("d1")
            && e.attrs.get("delay").map(String::as_str) == Some("500ms")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "cancel" && e.attrs.get("sendid").map(String::as_str) == Some("d1")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "send"
            && e.attrs.get("target").map(String::as_str) == Some("#_parent")
            && e.attrs.get("event").map(String::as_str) == Some("READY")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "send"
            && e.attrs.get("target").map(String::as_str) == Some("#_external")
            && e.attrs.get("event").map(String::as_str) == Some("STARTED")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "assign"
            && e.attrs.get("location").map(String::as_str) == Some("context")
            && e.attrs
                .get("expr")
                .is_some_and(|v| v.starts_with("__starlark_assign_"))
    }));
    assert!(elems.iter().any(|e| {
        e.name == "transition"
            && e.attrs.get("event").map(String::as_str) == Some("net.*")
            && e.attrs.get("target").map(String::as_str) == Some("done")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "transition"
            && e.attrs.get("event").map(String::as_str) == Some("*")
            && e.attrs.get("target").map(String::as_str) == Some("done")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "final" && e.attrs.get("id").map(String::as_str) == Some("done")
    }));
    assert!(elems.iter().any(|e| e.name == "donedata"));
    assert!(elems.iter().any(|e| {
        e.name == "content" && e.text == "{\"result\":\"ok\"}"
    }));
}

#[test]
fn scxml_export_compound_parallel_history_after_invoke_and_multi_target() {
    let src = r#"
S = state_space("boot", "work", "r1", "a1", "a2", "h1", "r2", "b1", "b2", "done")
chart = statechart(
    id = "rich_demo",
    initial = S.boot,
    states = {
        S.boot: state(
            after = [after(delay = 1000, outcomes = S.done)],
            invoke = invoke(
                src = "fetch_data",
                id = "fetcher",
                auto_forward = True,
                on_done = S.done,
                on_error = S.done,
            ),
            on = [
                transition(event = "JUMP", target = [S.a2, S.b2]),
                transition(event = "RESUME_H1", target = S.h1),
                transition(event = "START", target = S.work),
            ],
        ),
        S.work: parallel_state(
            states = {
                S.r1: compound_state(
                    initial = S.a1,
                    states = {
                        S.a1: state(on = [transition(event = "A", target = S.a2)]),
                        S.a2: state(),
                        S.h1: deep_history(target = S.a1),
                    },
                ),
                S.r2: compound_state(
                    initial = S.b1,
                    states = {
                        S.b1: state(on = [transition(event = "B", target = S.b2)]),
                        S.b2: state(),
                    },
                ),
            },
            on = [transition(event = "FINISH", target = S.done)],
        ),
        S.done: final_state(),
    },
)
"#;
    let compiled = compile_starlark_str("rich_demo.star", src, None).expect("compile");
    let xml = to_scxml(&compiled.ir);

    // Deterministic output across repeated calls.
    assert_eq!(xml, to_scxml(&compiled.ir));

    let elems = parse_well_formed_scxml(&xml);

    assert!(elems.iter().any(|e| {
        e.name == "parallel" && e.attrs.get("id").map(String::as_str) == Some("work")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "state"
            && e.attrs.get("id").map(String::as_str) == Some("r1")
            && e.attrs.get("initial").map(String::as_str) == Some("a1")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "history"
            && e.attrs.get("id").map(String::as_str) == Some("h1")
            && e.attrs.get("type").map(String::as_str) == Some("deep")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "transition"
            && e.attrs.get("event").map(String::as_str) == Some("JUMP")
            && e.attrs.get("target").map(String::as_str) == Some("a2 b2")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "invoke"
            && e.attrs.get("id").map(String::as_str) == Some("fetcher")
            && e.attrs.get("src").map(String::as_str) == Some("fetch_data")
            && e.attrs.get("autoforward").map(String::as_str) == Some("true")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "transition"
            && e.attrs.get("event").map(String::as_str) == Some("done.invoke.fetcher")
            && e.attrs.get("target").map(String::as_str) == Some("done")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "transition"
            && e.attrs.get("event").map(String::as_str) == Some("error.execution.fetcher")
            && e.attrs.get("target").map(String::as_str) == Some("done")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "send"
            && e.attrs.get("id").map(String::as_str) == Some("after_boot_0")
            && e.attrs.get("target").map(String::as_str) == Some("#_internal")
            && e.attrs.get("event").map(String::as_str) == Some("after.1000ms.boot.0")
            && e.attrs.get("delay").map(String::as_str) == Some("1000ms")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "cancel" && e.attrs.get("sendid").map(String::as_str) == Some("after_boot_0")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "transition"
            && e.attrs.get("event").map(String::as_str) == Some("after.1000ms.boot.0")
            && e.attrs.get("target").map(String::as_str) == Some("done")
    }));
    assert!(elems.iter().any(|e| {
        e.name == "final" && e.attrs.get("id").map(String::as_str) == Some("done")
    }));
}
