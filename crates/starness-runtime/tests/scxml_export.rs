//! Golden and structural tests for W3C SCXML 1.0 XML export (`starness_runtime::to_scxml`).

use starness_runtime::to_scxml;
use starness_starlark::compile_starlark_str;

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

    assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
    assert!(xml.contains(
        "<scxml xmlns=\"http://www.w3.org/2005/07/scxml\" version=\"1.0\" name=\"flat_demo\" initial=\"idle\">"
    ));
    assert!(xml.contains("&lt;"));
    assert!(xml.contains("&amp;"));
    assert!(xml.contains("&quot;"));
    assert!(xml.contains("<raise event=\"BOOT\"/>"));
    assert!(xml.contains("<send target=\"#_internal\" event=\"DELAYED\" id=\"d1\" delay=\"500ms\"/>"));
    assert!(xml.contains("<cancel sendid=\"d1\"/>"));
    assert!(xml.contains("<send target=\"#_parent\" event=\"READY\"/>"));
    assert!(xml.contains("<send target=\"#_external\" event=\"STARTED\">"));
    assert!(xml.contains("<assign location=\"context\" expr=\"__starlark_assign_"));
    assert!(xml.contains("<transition event=\"net.*\" target=\"done\"/>"));
    assert!(xml.contains("<transition event=\"*\" target=\"done\"/>"));
    assert!(xml.contains("<final id=\"done\">"));
    assert!(xml.contains("<donedata>"));
    assert!(xml.contains("<content>{&quot;result&quot;:&quot;ok&quot;}</content>"));
    assert!(xml.ends_with("</scxml>\n"));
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

    assert!(xml.contains("<parallel id=\"work\">"));
    assert!(xml.contains("<state id=\"r1\" initial=\"a1\">"));
    assert!(xml.contains("<history id=\"h1\" type=\"deep\">"));
    assert!(xml.contains("<transition event=\"JUMP\" target=\"a2 b2\"/>"));
    assert!(xml.contains("<invoke id=\"fetcher\" src=\"fetch_data\" autoforward=\"true\"/>"));
    assert!(xml.contains("<transition event=\"done.invoke.fetcher\" target=\"done\"/>"));
    assert!(xml.contains("<transition event=\"error.execution.fetcher\" target=\"done\"/>"));
    assert!(xml.contains("<send id=\"after_boot_0\" target=\"#_internal\" event=\"after.1000ms.boot.0\" delay=\"1000ms\"/>"));
    assert!(xml.contains("<cancel sendid=\"after_boot_0\"/>"));
    assert!(xml.contains("<transition event=\"after.1000ms.boot.0\" target=\"done\"/>"));
    assert!(xml.contains("<final id=\"done\"/>"));
}
