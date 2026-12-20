//! `proptest` fuzzing suite for `starness_ir::conversation` and `builtins::llm` adapters.
//!
//! 1. `fuzz_canonical_genai_roundtrip`: arbitrary `CanonicalMessage` values across all 4 roles
//!    and all 6 `ContentPart` variants (including `Custom` with known, custom, unknown, and
//!    missing `model_iden`s) round-trip cleanly through `serde_json` (`arbitrary_precision`) and
//!    `canonical_to_genai` / `genai_to_canonical`, never leaking opaque `Custom` data into `text()`.
//! 2. `fuzz_normalize_conversation_adversarial_inputs`: arbitrary mixed canonical, legacy, and
//!    malformed JSON values never panic and never attach a `ToolResult` with mismatched `call_id`.
//! 3. `fuzz_pair_and_cancel_tool_call_invariants`: arbitrary multi-turn tool-call histories with
//!    out-of-order results preserve exact pairing counts and idempotent cancellation synthesis.

use std::collections::HashMap;

use proptest::prelude::*;
use serde_json::{Map, Value, json};
use starness_ir::{
    CanonicalMessage, ContentPart, MessageRole, normalize_conversation, pair_tool_results,
    synthesize_cancelled_results, unpaired_tool_calls,
};
use starness_runtime::builtins::llm::{canonical_to_genai, genai_to_canonical};

fn arb_role() -> impl Strategy<Value = MessageRole> {
    prop_oneof![
        Just(MessageRole::System),
        Just(MessageRole::User),
        Just(MessageRole::Assistant),
        Just(MessageRole::Tool),
    ]
}

fn arb_short_str() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_./:-]{0,20}"
}

fn arb_non_empty_id() -> impl Strategy<Value = String> {
    "[a-z0-9_]{1,12}"
}

fn arb_json_leaf() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-1000i64..=1000i64).prop_map(|n| json!(n)),
        (-100i32..=100i32).prop_map(|n| json!(f64::from(n) / 4.0)),
        arb_short_str().prop_map(Value::String),
    ]
}

fn arb_json_value() -> impl Strategy<Value = Value> {
    arb_json_leaf().prop_recursive(3, 24, 5, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map("[a-z_]{1,8}", inner, 0..4)
                .prop_map(|m| Value::Object(m.into_iter().collect::<Map<String, Value>>())),
        ]
    })
}

fn arb_known_provider() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("openai".to_owned()),
        Just("openai_resp".to_owned()),
        Just("anthropic".to_owned()),
        Just("open_router".to_owned()),
        Just("gemini".to_owned()),
        Just("gemini_ix".to_owned()),
        (0u8..=5u8).prop_map(|n| format!("genai_{n}")),
    ]
}

fn arb_content_part() -> impl Strategy<Value = ContentPart> {
    prop_oneof![
        arb_short_str().prop_map(|text| ContentPart::Text { text }),
        (arb_short_str(), prop::option::of(arb_non_empty_id()))
            .prop_map(|(text, signature)| ContentPart::Thought { text, signature }),
        (
            arb_non_empty_id(),
            prop_oneof![
                Just("bash".to_owned()),
                Just("read_file".to_owned()),
                Just("search".to_owned()),
            ],
            arb_json_value(),
            prop::option::of(prop::collection::vec(arb_non_empty_id(), 0..3)),
        )
            .prop_map(|(call_id, name, arguments, thought_signatures)| {
                ContentPart::ToolCall {
                    call_id,
                    name,
                    arguments,
                    thought_signatures,
                }
            }),
        (
            arb_non_empty_id(),
            prop::option::of(arb_non_empty_id()),
            arb_json_value(),
            any::<bool>(),
        )
            .prop_map(|(call_id, name, content, is_error)| ContentPart::ToolResult {
                call_id,
                name,
                content,
                is_error,
            }),
        (
            prop_oneof![
                Just("image/png".to_owned()),
                Just("image/jpeg".to_owned()),
                Just("application/pdf".to_owned()),
            ],
            prop::option::of(arb_non_empty_id()),
            prop_oneof![
                Just("aGVsbG8=".to_owned()).prop_map(|b64| (true, b64)),
                Just("https://example.com/file.bin".to_owned()).prop_map(|u| (false, u)),
            ],
        )
            .prop_map(|(content_type, name, (is_b64, raw))| {
                let data_url_or_ref = if is_b64 {
                    format!("data:{content_type};base64,{raw}")
                } else {
                    raw
                };
                ContentPart::Binary {
                    content_type,
                    name,
                    data_url_or_ref,
                }
            }),
        (
            prop_oneof![
                arb_known_provider().prop_map(Some),
                Just(Some("unknown_vendor".to_owned())),
                Just(None),
            ],
            prop::option::of(arb_non_empty_id()),
            arb_json_value(),
        )
            .prop_map(|(provider, model_name, data)| {
                let mut obj = match data {
                    Value::Object(m) => m,
                    other => {
                        let mut m = Map::new();
                        m.insert("value".to_owned(), other);
                        m
                    }
                };
                obj.insert(
                    "__opaque_sentinel".to_owned(),
                    Value::String("OPAQUE_CUSTOM_LEAK_CHECK".to_owned()),
                );
                ContentPart::Custom {
                    provider,
                    model_name,
                    data: Value::Object(obj),
                }
            }),
    ]
}

fn arb_canonical_message() -> impl Strategy<Value = CanonicalMessage> {
    (arb_role(), prop::collection::vec(arb_content_part(), 0..6))
        .prop_map(|(role, parts)| CanonicalMessage { role, parts })
}

fn arb_adversarial_raw_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        arb_canonical_message().prop_map(|m| serde_json::to_value(m).unwrap()),
        // Legacy single tool result
        (
            prop_oneof![arb_non_empty_id(), Just(String::new())],
            prop_oneof![Just("bash"), Just("read_file")],
            arb_json_value(),
            any::<bool>(),
        )
            .prop_map(|(call_id, name, content, is_error)| {
                json!({
                    "role": "tool",
                    "call_id": call_id,
                    "fn_name": name,
                    "content": content,
                    "is_error": is_error,
                })
            }),
        // Legacy batched tool results
        prop::collection::vec(
            (
                prop_oneof![arb_non_empty_id(), Just(String::new())],
                arb_json_value(),
                any::<bool>(),
            ),
            0..4
        )
        .prop_map(|items| {
            let results: Vec<Value> = items
                .into_iter()
                .map(|(call_id, content, is_error)| {
                    json!({
                        "call_id": call_id,
                        "fn_name": "bash",
                        "content": content,
                        "is_error": is_error,
                    })
                })
                .collect();
            json!({ "role": "tool", "results": results })
        }),
        // Legacy user message with attachments
        (arb_short_str(), prop::collection::vec(arb_short_str(), 0..3)).prop_map(|(text, names)| {
            let attachments: Vec<Value> = names
                .into_iter()
                .map(|name| json!({"name": name, "content_type": "text/plain"}))
                .collect();
            json!({ "role": "user", "text": text, "attachments": attachments })
        }),
        // Arbitrary garbage JSON
        arb_json_value(),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn fuzz_canonical_genai_roundtrip(msg in arb_canonical_message()) {
        // 1. Canonical JSON serde round-trip under arbitrary_precision.
        let encoded = serde_json::to_value(&msg).expect("serialize CanonicalMessage");
        let decoded: CanonicalMessage =
            serde_json::from_value(encoded).expect("deserialize CanonicalMessage");
        prop_assert_eq!(&decoded, &msg);

        // 2. Opaque Custom data must never leak into human-visible text().
        let text = decoded.text();
        prop_assert!(
            !text.contains("OPAQUE_CUSTOM_LEAK_CHECK"),
            "opaque Custom sentinel leaked into text(): {text:?}"
        );

        // 3. Round-trip through genai ChatMessage preserves core semantics without panicking.
        let native = canonical_to_genai(&decoded);
        let back = genai_to_canonical(&native);
        prop_assert_eq!(back.role, decoded.role);

        let orig_calls = decoded.tool_calls();
        let back_calls = back.tool_calls();
        prop_assert_eq!(back_calls.len(), orig_calls.len());
        for (a, b) in orig_calls.iter().zip(back_calls.iter()) {
            prop_assert_eq!(&a.call_id, &b.call_id);
            prop_assert_eq!(&a.name, &b.name);
            prop_assert_eq!(&a.arguments, &b.arguments);
            prop_assert_eq!(&a.thought_signatures, &b.thought_signatures);
        }

        let orig_results = decoded.tool_results();
        let back_results = back.tool_results();
        prop_assert_eq!(back_results.len(), orig_results.len());
        for (a, b) in orig_results.iter().zip(back_results.iter()) {
            prop_assert_eq!(&a.call_id, &b.call_id);
            let expected_name = a.name.as_deref().filter(|s| !s.is_empty());
            prop_assert_eq!(b.name.as_deref(), expected_name);
        }

        let orig_bins: Vec<_> = decoded
            .parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Binary { content_type, name, data_url_or_ref } => {
                    Some((content_type, name, data_url_or_ref))
                }
                _ => None,
            })
            .collect();
        let back_bins: Vec<_> = back
            .parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Binary { content_type, name, data_url_or_ref } => {
                    Some((content_type, name, data_url_or_ref))
                }
                _ => None,
            })
            .collect();
        prop_assert_eq!(back_bins, orig_bins);

        let is_valid_known_provider = |p: &str| {
            matches!(
                p,
                "openai" | "openai_resp" | "anthropic" | "open_router" | "gemini" | "gemini_ix"
            ) || p.starts_with("genai_")
        };
        let orig_customs: Vec<_> = decoded
            .parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Custom { provider, model_name, data } => {
                    let keep = match provider.as_deref() {
                        None => true,
                        Some(p) => is_valid_known_provider(p) && model_name.is_some(),
                    };
                    keep.then_some((provider, model_name, data))
                }
                _ => None,
            })
            .collect();
        let back_customs: Vec<_> = back
            .parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Custom { provider, model_name, data } => {
                    Some((provider, model_name, data))
                }
                _ => None,
            })
            .collect();
        prop_assert_eq!(back_customs.len(), orig_customs.len());
        for ((orig_p, orig_m, orig_d), (back_p, back_m, back_d)) in
            orig_customs.iter().zip(back_customs.iter())
        {
            prop_assert_eq!(back_d, orig_d);
            if orig_p.as_deref().is_some_and(is_valid_known_provider) && orig_m.is_some() {
                prop_assert_eq!(back_p, orig_p);
                prop_assert_eq!(back_m, orig_m);
            } else {
                prop_assert_eq!(*back_p, &None);
                prop_assert_eq!(*back_m, &None);
            }
        }
    }

    #[test]
    fn fuzz_normalize_conversation_adversarial_inputs(
        raw in prop::collection::vec(arb_adversarial_raw_value(), 0..10),
    ) {
        // Track unique non-empty call_id -> tagged marker content from explicit tool results.
        let mut marker_by_id: HashMap<String, String> = HashMap::new();
        for item in &raw {
            if let Some(parts) = item.get("parts").and_then(Value::as_array) {
                for part in parts {
                    if let Some(tr) = part.get("tool_result").and_then(Value::as_object)
                        && let Some(cid) = tr.get("call_id").and_then(Value::as_str)
                        && !cid.is_empty()
                    {
                        marker_by_id.insert(cid.to_owned(), format!("marker:{cid}"));
                    }
                }
            }
        }

        // Inject one unambiguous pair of out-of-order tagged tool calls/results to ensure zero cross-wiring.
        let mut extended = raw;
        extended.push(json!({
            "role": "assistant",
            "parts": [
                { "tool_call": { "call_id": "fuzz_a", "name": "bash", "arguments": {"i": 1} } },
                { "tool_call": { "call_id": "fuzz_b", "name": "bash", "arguments": {"i": 2} } },
            ]
        }));
        extended.push(json!({
            "role": "tool",
            "parts": [
                { "tool_result": { "call_id": "fuzz_b", "name": "bash", "content": {"owner": "fuzz_b"}, "is_error": false } },
                { "tool_result": { "call_id": "fuzz_a", "name": "bash", "content": {"owner": "fuzz_a"}, "is_error": true } },
            ]
        }));

        let normalized = normalize_conversation(&extended);
        for msg in &normalized {
            prop_assert!(!msg.text.contains("OPAQUE_CUSTOM_LEAK_CHECK"));
            for tc in &msg.tool_calls {
                if tc.call_id.as_deref() == Some("fuzz_a") {
                    prop_assert_eq!(tc.output.as_ref().and_then(|o| o.get("owner")).and_then(Value::as_str), Some("fuzz_a"));
                    prop_assert!(tc.is_error);
                }
                if tc.call_id.as_deref() == Some("fuzz_b") {
                    prop_assert_eq!(tc.output.as_ref().and_then(|o| o.get("owner")).and_then(Value::as_str), Some("fuzz_b"));
                    prop_assert!(!tc.is_error);
                }
            }
        }
    }

    #[test]
    fn fuzz_pair_and_cancel_tool_call_invariants(
        specs in prop::collection::vec(
            (
                prop_oneof![Just("bash"), Just("read_file"), Just("grep")],
                any::<bool>(),
            ),
            0..12
        ),
        shuffle_seed in any::<usize>(),
    ) {
        let mut messages = Vec::new();
        let mut call_parts = Vec::new();
        let mut result_parts = Vec::new();

        for (idx, (name, has_result)) in specs.iter().enumerate() {
            let call_id = format!("call_{idx}");
            call_parts.push(ContentPart::ToolCall {
                call_id: call_id.clone(),
                name: (*name).to_owned(),
                arguments: json!({"idx": idx}),
                thought_signatures: None,
            });
            if *has_result {
                result_parts.push(ContentPart::ToolResult {
                    call_id,
                    name: Some((*name).to_owned()),
                    content: json!({"ok": true, "idx": idx}),
                    is_error: idx % 3 == 0,
                });
            }
        }

        if !call_parts.is_empty() {
            messages.push(CanonicalMessage {
                role: MessageRole::Assistant,
                parts: call_parts,
            });
        }
        if !result_parts.is_empty() {
            let rot = shuffle_seed % result_parts.len();
            result_parts.rotate_left(rot);
            messages.push(CanonicalMessage {
                role: MessageRole::Tool,
                parts: result_parts,
            });
        }

        let paired = pair_tool_results(&messages);
        prop_assert_eq!(paired.len(), specs.len());
        let expected_unpaired: Vec<String> = specs
            .iter()
            .enumerate()
            .filter(|(_, (_, has_result))| !*has_result)
            .map(|(idx, _)| format!("call_{idx}"))
            .collect();

        let unpaired = unpaired_tool_calls(&messages);
        let unpaired_ids: Vec<String> = unpaired.iter().map(|c| c.call_id.clone()).collect();
        prop_assert_eq!(&unpaired_ids, &expected_unpaired);

        let cancelled = synthesize_cancelled_results(&messages, "fuzz cancel");
        if expected_unpaired.is_empty() {
            prop_assert!(cancelled.is_none());
        } else {
            let msg = cancelled.expect("expected cancelled tool message");
            let cancelled_ids: Vec<String> =
                msg.tool_results().into_iter().map(|r| r.call_id).collect();
            prop_assert_eq!(cancelled_ids, expected_unpaired);
            prop_assert!(msg.tool_results().iter().all(|r| r.is_error));

            messages.push(msg);
            prop_assert!(unpaired_tool_calls(&messages).is_empty());
            prop_assert!(synthesize_cancelled_results(&messages, "second pass").is_none());
        }
    }
}
