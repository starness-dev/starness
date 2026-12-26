#![allow(clippy::too_many_arguments)]

use anyhow::bail;
use indexmap::IndexSet;
use starness_ir::{SecretSource, SendTarget, SourceSpan, StateId};
use starlark::codemap::FileSpan;
use starlark::environment::{Globals, GlobalsBuilder, LibraryExtension};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::syntax::{Dialect, DialectTypes};
use starlark::values::dict::UnpackDictEntries;
use starlark::values::enumeration::EnumValue;
use starlark::values::list::{AllocList, UnpackList};
use starlark::values::none::NoneOr;
use starlark::values::record::Record;
use starlark::values::tuple::UnpackTuple;
use starlark::values::typing::{StarlarkCallable, StarlarkCallableParamAny};
use starlark::values::{FrozenValue, UnpackValue, Value, ValueLike};

use crate::schema::{
    alloc_plain_json, derive_llm_schema_in_eval, instantiate_record_in_eval,
    parse_record_schema_value, update_record_or_dict,
};
use crate::types::{
    ActionDataGen, ActionInput, AfterDataGen, AgentToolDataGen, ArtifactMode, AssignCallable,
    BatchItemsInput, DelayInput, FrozenStarlarkMachine, GuardExprGen, GuardInput,
    INVOKE_STATECHART_REF_KEY, InvokeDataGen, InvokeInputGen, InvokeOutcomesInput,
    JsonHolder, NodeKindDataGen, OneOrManyAfter, OneOrManyInvoke, OutcomeDataGen, SendTargetHolder,
    SpanHolder,
    StarlarkAction, StarlarkAfter, StarlarkAgentTool, StarlarkBudget, StarlarkGuard,
    StarlarkInvoke, StarlarkMachine, StarlarkOutcome, StarlarkSecret, StarlarkStateId,
    StarlarkStateNode, StarlarkStateSpace, StarlarkTransition, StateIdOrStr, StateNodeDataGen,
    SymbolOrEnum, TargetInput, TransitionDataGen, TransitionKindDataGen, TypeShapeHolder,
    build_and_validate_machine, clone_invoke_to_value,
    clone_node_to_value, clone_transition_to_value, unpack_invoke_input_value,
    value_to_plain_json, value_to_plain_json_with_secrets,
};

fn file_span_to_source_span(fs: &FileSpan) -> SourceSpan {
    let resolved = fs.resolve();
    SourceSpan::new(
        resolved.file,
        (resolved.span.begin.line + 1) as u32,
        (resolved.span.begin.column + 1) as u32,
        (resolved.span.end.line + 1) as u32,
        (resolved.span.end.column + 1) as u32,
    )
}

/// Captures the innermost non-`@starness/` user call-site span from Starlark's call stack.
fn capture_user_span<'v>(eval: &Evaluator<'v, '_, '_>) -> SpanHolder {
    for n in 0..eval.call_stack_count() {
        if let Some(loc) = eval.call_stack_nth_location(n)
            && !loc.filename().starts_with("@starness/")
        {
            return SpanHolder(Some(file_span_to_source_span(&loc)));
        }
    }
    SpanHolder(
        eval.call_stack_top_location()
            .map(|loc| file_span_to_source_span(&loc)),
    )
}

fn stamp_outcome_spans<'v>(outcomes: &mut [OutcomeDataGen<Value<'v>>], fallback: &SpanHolder) {
    for out in outcomes {
        if out.span.0.is_none() {
            out.span = fallback.clone();
        }
    }
}

fn validate_mcp_tool_name(name: &str, fn_label: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("{fn_label} `name` must not be empty");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!(
            "{fn_label} `name` `{trimmed}` must contain only ASCII letters, digits, `_`, or `-`"
        );
    }
    Ok(trimmed.to_owned())
}

fn build_artifact_tool<'v>(
    name: &str,
    schema: Value<'v>,
    description: &str,
    mode: Option<SymbolOrEnum>,
    required: bool,
    validate: NoneOr<StarlarkCallable<'v, (FrozenValue, FrozenValue), NoneOr<String>>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<StarlarkAgentTool<'v>> {
    let tool_name = validate_mcp_tool_name(name, "artifact_tool")?;
    let shape = parse_record_schema_value(schema, eval.heap())?;
    let resolved_mode = match mode {
        Some(m) => ArtifactMode::parse(&m.0)?,
        None => ArtifactMode::Replace,
    };
    Ok(StarlarkAgentTool {
        data: AgentToolDataGen::Artifact {
            name: tool_name,
            description: description.to_owned(),
            shape: TypeShapeHolder(shape),
            schema_ctor: schema,
            mode: resolved_mode,
            required,
            validate: validate.into_option().map(|c| c.0),
        },
    })
}

fn build_read_tool<'v>(
    name: &str,
    handler: StarlarkCallable<'v, StarlarkCallableParamAny, FrozenValue>,
    description: &str,
    schema: NoneOr<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<StarlarkAgentTool<'v>> {
    let tool_name = validate_mcp_tool_name(name, "read_tool")?;
    let (shape_opt, ctor_opt) = match schema.into_option() {
        Some(s) if !s.is_none() => {
            let parsed = parse_record_schema_value(s, eval.heap())?;
            (Some(TypeShapeHolder(parsed)), Some(s))
        }
        _ => (None, None),
    };
    Ok(StarlarkAgentTool {
        data: AgentToolDataGen::Read {
            name: tool_name,
            description: description.to_owned(),
            shape: shape_opt,
            schema_ctor: ctor_opt,
            handler: handler.0,
        },
    })
}

fn unpack_optional_json(val: Option<Value<'_>>) -> anyhow::Result<Option<JsonHolder>> {
    match val {
        Some(v) if !v.is_none() => Ok(Some(JsonHolder(value_to_plain_json(v, "output")?))),
        _ => Ok(None),
    }
}

fn unpack_optional_meta(val: Option<Value<'_>>) -> anyhow::Result<Option<JsonHolder>> {
    match val {
        Some(v) if !v.is_none() => {
            let json = value_to_plain_json(v, "meta")?;
            if !json.is_object() {
                bail!("`meta` must be a dict or record, got `{}`", v.get_type());
            }
            Ok(Some(JsonHolder(json)))
        }
        _ => Ok(None),
    }
}

#[starlark_module]
#[starlark_types(
    StarlarkStateId as StateId,
    StarlarkStateSpace as StateSpace,
    StarlarkGuard as Guard,
    StarlarkAction as ActionSpec,
    StarlarkTransition as Transition,
    StarlarkOutcome as Outcome,
    StarlarkAfter as After,
    StarlarkAgentTool as AgentTool,
    StarlarkBudget as Budget,
    StarlarkSecret as Secret,
    StarlarkInvoke as Invoke,
    StarlarkStateNode as StateNode,
    StarlarkMachine as StateChart,
    StarlarkMachine as StateMachine
)]
pub fn register_dsl(builder: &mut GlobalsBuilder) {
    /// Declares a strongly typed `StateId` handle.
    fn state_id(name: &str) -> anyhow::Result<StarlarkStateId> {
        if name.trim().is_empty() {
            bail!("state_id name must not be empty");
        }
        Ok(StarlarkStateId(StateId::new(name)))
    }

    /// Declares a typed namespace of `StateId` handles without repeating names.
    fn state_space(
        #[starlark(args)] names: UnpackTuple<String>,
    ) -> anyhow::Result<StarlarkStateSpace> {
        if names.items.is_empty() {
            bail!("state_space(...) requires at least one state name");
        }
        let mut set = IndexSet::new();
        for name in names.items {
            if name.trim().is_empty() {
                bail!("state_space(...) state names must not be empty");
            }
            if !set.insert(name.clone()) {
                bail!("duplicate state name `{name}` in state_space(...)");
            }
        }
        Ok(StarlarkStateSpace::new(set))
    }

    /// References a named host-side guard registered in Rust.
    fn named_guard<'v>(name: SymbolOrEnum) -> anyhow::Result<StarlarkGuard<'v>> {
        Ok(StarlarkGuard {
            expr: GuardExprGen::Named(name.0),
        })
    }

    /// Harel `In(state)` guard: evaluates to `True` while `state` is active (e.g. in a sibling parallel region).
    fn state_in<'v>(
        state: &StarlarkStateId,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkGuard<'v>> {
        Ok(StarlarkGuard {
            expr: GuardExprGen::StateIn {
                state_id: state.0.0.clone(),
                span: capture_user_span(eval),
            },
        })
    }

    /// Logical AND combinator over one or more guards.
    fn all_of<'v>(
        #[starlark(args)] guards: UnpackTuple<GuardInput<'v>>,
    ) -> anyhow::Result<StarlarkGuard<'v>> {
        if guards.items.is_empty() {
            bail!("all_of(...) requires at least one guard");
        }
        Ok(StarlarkGuard {
            expr: GuardExprGen::AllOf(guards.items.into_iter().map(|g| g.0).collect()),
        })
    }

    /// Logical OR combinator over one or more guards.
    fn any_of<'v>(
        #[starlark(args)] guards: UnpackTuple<GuardInput<'v>>,
    ) -> anyhow::Result<StarlarkGuard<'v>> {
        if guards.items.is_empty() {
            bail!("any_of(...) requires at least one guard");
        }
        Ok(StarlarkGuard {
            expr: GuardExprGen::AnyOf(guards.items.into_iter().map(|g| g.0).collect()),
        })
    }

    /// Logical negation combinator for a guard.
    fn not_<'v>(guard: GuardInput<'v>) -> anyhow::Result<StarlarkGuard<'v>> {
        Ok(StarlarkGuard {
            expr: GuardExprGen::Not(Box::new(guard.0)),
        })
    }

    /// Built-in action that queues an internal event to this machine (optionally delayed and cancellable via `id`).
    fn raise_event<'v>(
        #[starlark(require = named)] event: SymbolOrEnum,
        #[starlark(require = named)] payload: Option<Value<'v>>,
        #[starlark(require = named)] delay: Option<DelayInput<'v>>,
        #[starlark(require = named)] id: Option<&str>,
    ) -> anyhow::Result<StarlarkAction<'v>> {
        let payload_json = match payload {
            Some(v) if !v.is_none() => value_to_plain_json(v, "raise_event.payload")?,
            _ => serde_json::Value::Null,
        };
        Ok(StarlarkAction {
            data: ActionDataGen::Raise {
                event: event.0,
                payload: JsonHolder(payload_json),
                delay: delay.map(|d| d.0),
                id: id.map(str::to_owned),
            },
        })
    }

    /// Built-in action that cancels a pending delayed `raise_event` or `send_to` by its `id`.
    fn cancel_send<'v>(#[starlark(require = named)] id: &str) -> anyhow::Result<StarlarkAction<'v>> {
        if id.trim().is_empty() {
            bail!("cancel_send `id` must not be empty");
        }
        Ok(StarlarkAction {
            data: ActionDataGen::Cancel {
                send_id: id.to_owned(),
            },
        })
    }

    /// Built-in action that emits an external event to observers / `runner.take_emitted()` / SSE `/trace`.
    /// `payload` may be a static JSON-serializable value or a callable `(ctx, event) -> Any` / `(ctx) -> Any`.
    fn emit_event<'v>(
        #[starlark(require = named)] event: SymbolOrEnum,
        #[starlark(require = named)] payload: Option<Value<'v>>,
    ) -> anyhow::Result<StarlarkAction<'v>> {
        let (payload_json, payload_fn) = match payload {
            Some(v) if !v.is_none() => {
                if starlark::values::record::Record::from_value(v).is_none()
                    && starlark::values::enumeration::EnumValue::from_value(v).is_none()
                    && <starlark::values::typing::StarlarkCallable<
                        starlark::values::typing::StarlarkCallableParamAny,
                        starlark::values::FrozenValue,
                    > as starlark::values::UnpackValue>::unpack_value_impl(v)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    (serde_json::Value::Null, Some(v))
                } else {
                    (value_to_plain_json(v, "emit_event.payload")?, None)
                }
            }
            _ => (serde_json::Value::Null, None),
        };
        Ok(StarlarkAction {
            data: ActionDataGen::Emit {
                event: event.0,
                payload: JsonHolder(payload_json),
                payload_fn,
            },
        })
    }

    /// Built-in action that sends an event to another actor (`"parent"`, `"self"`, child id, or system id).
    fn send_to<'v>(
        #[starlark(require = named)] to: &str,
        #[starlark(require = named)] event: SymbolOrEnum,
        #[starlark(require = named)] payload: Option<Value<'v>>,
        #[starlark(require = named)] delay: Option<DelayInput<'v>>,
        #[starlark(require = named)] id: Option<&str>,
    ) -> anyhow::Result<StarlarkAction<'v>> {
        let payload_json = match payload {
            Some(v) if !v.is_none() => value_to_plain_json(v, "send_to.payload")?,
            _ => serde_json::Value::Null,
        };
        Ok(StarlarkAction {
            data: ActionDataGen::SendTo {
                target: SendTargetHolder(SendTarget::parse(to)),
                event: event.0,
                payload: JsonHolder(payload_json),
                delay: delay.map(|d| d.0),
                id: id.map(str::to_owned),
            },
        })
    }

    /// Built-in action that sends an event to the parent machine when invoked as a child actor.
    fn send_parent<'v>(
        #[starlark(require = named)] event: SymbolOrEnum,
        #[starlark(require = named)] payload: Option<Value<'v>>,
    ) -> anyhow::Result<StarlarkAction<'v>> {
        let payload_json = match payload {
            Some(v) if !v.is_none() => value_to_plain_json(v, "send_parent.payload")?,
            _ => serde_json::Value::Null,
        };
        Ok(StarlarkAction {
            data: ActionDataGen::SendTo {
                target: SendTargetHolder(SendTarget::Parent),
                event: event.0,
                payload: JsonHolder(payload_json),
                delay: None,
                id: None,
            },
        })
    }

    /// Built-in action that appends a static value to the interpreter's log buffer (`runner.take_logs()`).
    fn log_action<'v>(expr: Value<'v>) -> anyhow::Result<StarlarkAction<'v>> {
        Ok(StarlarkAction {
            data: ActionDataGen::Log {
                expr: JsonHolder(value_to_plain_json(expr, "log_action")?),
            },
        })
    }

    /// Built-in action that runs a pure `(ctx, event) -> ctx` context reducer in `entry`, `exit`, or `actions`.
    fn assign<'v>(reducer: AssignCallable<'v>) -> anyhow::Result<StarlarkAction<'v>> {
        Ok(StarlarkAction {
            data: ActionDataGen::Assign(reducer.0),
        })
    }

    /// Built-in action that dynamically spawns a child actor (by `src` service or `chart` statechart)
    /// that outlives the current state until `stop_child(id = ...)` or parent termination.
    fn spawn_child<'v>(
        #[starlark(require = named)] id: &str,
        #[starlark(require = named, default = NoneOr::None)] src: NoneOr<SymbolOrEnum>,
        #[starlark(require = named)] chart: Option<Value<'v>>,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named, default = false)] auto_forward: bool,
    ) -> anyhow::Result<StarlarkAction<'v>> {
        if id.trim().is_empty() {
            bail!("spawn_child `id` must not be empty");
        }
        let input_data = match input {
            Some(val) if !val.is_none() => unpack_invoke_input_value(val)?,
            _ => InvokeInputGen::Json(JsonHolder(serde_json::Value::Null)),
        };
        let (service_src, service_input) = match (src.into_option(), chart) {
            (Some(_), Some(_)) => {
                bail!("spawn_child(...) accepts either `src` or `chart`, not both");
            }
            (None, None) => {
                bail!("spawn_child(...) requires either `src = ...` or `chart = ...`");
            }
            (Some(s), None) => {
                if s.0.trim().is_empty() {
                    bail!("spawn_child `src` must not be empty");
                }
                (s.0, input_data)
            }
            (None, Some(chart_val)) => {
                let chart_id = extract_statechart_id(chart_val, "spawn_child")?;
                let entries = vec![
                    ("chart".to_owned(), InvokeInputGen::StateChart(chart_val)),
                    (
                        INVOKE_STATECHART_REF_KEY.to_owned(),
                        InvokeInputGen::Json(JsonHolder(serde_json::Value::String(chart_id))),
                    ),
                    ("input".to_owned(), input_data),
                ];
                (
                    crate::stdlib::BUILTIN_STATECHART_SERVICE.to_owned(),
                    InvokeInputGen::Object(entries),
                )
            }
        };
        Ok(StarlarkAction {
            data: ActionDataGen::SpawnChild {
                id: id.to_owned(),
                src: service_src,
                input: service_input,
                auto_forward,
            },
        })
    }

    /// Built-in action that stops a dynamically spawned child actor by `id`.
    fn stop_child<'v>(#[starlark(require = named)] id: &str) -> anyhow::Result<StarlarkAction<'v>> {
        if id.trim().is_empty() {
            bail!("stop_child `id` must not be empty");
        }
        Ok(StarlarkAction {
            data: ActionDataGen::StopChild { id: id.to_owned() },
        })
    }

    /// Declares a typed state transition.
    fn transition<'v>(
        #[starlark(require = named)] event: SymbolOrEnum,
        #[starlark(require = named)] target: Option<TargetInput>,
        #[starlark(require = named)] guard: Option<GuardInput<'v>>,
        #[starlark(require = named, default = UnpackList::default())] actions: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named)] assign: Option<AssignCallable<'v>>,
        #[starlark(require = named, default = false)] reenter: bool,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkTransition<'v>> {
        let targets = match target {
            Some(t) => t.into_targets()?,
            None => Vec::new(),
        };
        Ok(StarlarkTransition {
            data: TransitionDataGen {
                event: event.0,
                kind: TransitionKindDataGen::Transition {
                    targets,
                    guard: guard.map(|g| g.0),
                    actions: actions.items.into_iter().map(|a| a.0).collect(),
                    assign: assign.map(|c| c.0),
                    reenter,
                },
                description: description.map(str::to_owned),
                span: capture_user_span(eval),
            },
        })
    }

    /// Declares an internal self-transition that executes actions/reducers without exiting the state.
    fn internal_transition<'v>(
        #[starlark(require = named)] event: SymbolOrEnum,
        #[starlark(require = named)] guard: Option<GuardInput<'v>>,
        #[starlark(require = named, default = UnpackList::default())] actions: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named)] assign: Option<AssignCallable<'v>>,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkTransition<'v>> {
        Ok(StarlarkTransition {
            data: TransitionDataGen {
                event: event.0,
                kind: TransitionKindDataGen::Transition {
                    targets: Vec::new(),
                    guard: guard.map(|g| g.0),
                    actions: actions.items.into_iter().map(|a| a.0).collect(),
                    assign: assign.map(|c| c.0),
                    reenter: false,
                },
                description: description.map(str::to_owned),
                span: capture_user_span(eval),
            },
        })
    }

    /// Explicitly forbids `event` in a state, consuming it so ancestor superstates do not handle it.
    fn forbid<'v>(
        #[starlark(require = named)] event: SymbolOrEnum,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkTransition<'v>> {
        Ok(StarlarkTransition {
            data: TransitionDataGen {
                event: event.0,
                kind: TransitionKindDataGen::Forbid,
                description: description.map(str::to_owned),
                span: capture_user_span(eval),
            },
        })
    }

    /// Declares a transition outcome branch used by `always`, `after`, `on_done`, and `invoke`.
    fn outcome<'v>(
        #[starlark(require = named)] target: Option<TargetInput>,
        #[starlark(require = named)] guard: Option<GuardInput<'v>>,
        #[starlark(require = named, default = UnpackList::default())] actions: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named)] assign: Option<AssignCallable<'v>>,
        #[starlark(require = named, default = false)] reenter: bool,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkOutcome<'v>> {
        let targets = match target {
            Some(t) => t.into_targets()?,
            None => Vec::new(),
        };
        Ok(StarlarkOutcome {
            data: OutcomeDataGen {
                targets,
                guard: guard.map(|g| g.0),
                actions: actions.items.into_iter().map(|a| a.0).collect(),
                assign: assign.map(|c| c.0),
                reenter,
                description: description.map(str::to_owned),
                span: capture_user_span(eval),
            },
        })
    }

    /// Declares a delayed (`after`) timer transition fired after `delay`.
    fn after<'v>(
        #[starlark(require = named)] delay: DelayInput<'v>,
        #[starlark(require = named)] target: Option<TargetInput>,
        #[starlark(require = named)] guard: Option<GuardInput<'v>>,
        #[starlark(require = named, default = UnpackList::default())] actions: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named)] assign: Option<AssignCallable<'v>>,
        #[starlark(require = named, default = false)] reenter: bool,
        #[starlark(require = named)] description: Option<&str>,
        #[starlark(require = named)] outcomes: Option<InvokeOutcomesInput<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkAfter<'v>> {
        let span = capture_user_span(eval);
        let has_inline = target.is_some()
            || guard.is_some()
            || !actions.items.is_empty()
            || assign.is_some()
            || reenter
            || description.is_some();
        let mut resolved_outcomes = match (outcomes, has_inline) {
            (Some(_), true) => {
                bail!(
                    "after(...) accepts either inline `target`/`guard`/`actions`/`assign` OR `outcomes = [...]`, not both"
                );
            }
            (Some(branches), false) => {
                if branches.0.is_empty() {
                    bail!("after(..., outcomes = [...]) must not be empty");
                }
                branches.0
            }
            (None, _) => {
                let targets = match target {
                    Some(t) => t.into_targets()?,
                    None => Vec::new(),
                };
                vec![OutcomeDataGen {
                    targets,
                    guard: guard.map(|g| g.0),
                    actions: actions.items.into_iter().map(|a| a.0).collect(),
                    assign: assign.map(|c| c.0),
                    reenter,
                    description: description.map(str::to_owned),
                    span: span.clone(),
                }]
            }
        };
        stamp_outcome_spans(&mut resolved_outcomes, &span);

        Ok(StarlarkAfter {
            data: AfterDataGen {
                delay: delay.0,
                outcomes: resolved_outcomes,
                span,
            },
        })
    }

    /// Declares an invoked host service or child statechart started on state entry and cancelled on exit.
    fn invoke<'v>(
        #[starlark(require = named)] src: SymbolOrEnum,
        #[starlark(require = named, default = NoneOr::None)] id: NoneOr<&str>,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] on_done: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] on_error: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        #[starlark(require = named, default = false)] auto_forward: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkInvoke<'v>> {
        if src.0.trim().is_empty() {
            bail!("invoke `src` must not be empty");
        }
        let id_opt = id.into_option();
        if let Some(explicit_id) = id_opt
            && explicit_id.trim().is_empty()
        {
            bail!("invoke `id` must not be empty");
        }

        let span = capture_user_span(eval);
        let input_data = match input {
            Some(val) if !val.is_none() => unpack_invoke_input_value(val)?,
            _ => InvokeInputGen::Json(JsonHolder(serde_json::Value::Null)),
        };
        let mut on_done_outcomes = on_done.into_option().map(|o| o.0).unwrap_or_default();
        let mut on_error_outcomes = on_error.into_option().map(|o| o.0).unwrap_or_default();
        stamp_outcome_spans(&mut on_done_outcomes, &span);
        stamp_outcome_spans(&mut on_error_outcomes, &span);

        Ok(StarlarkInvoke {
            data: InvokeDataGen {
                id: id_opt.map(str::to_owned),
                src: src.0,
                input: input_data,
                on_done: on_done_outcomes,
                on_error: on_error_outcomes,
                auto_forward,
                branch_name: None,
                span,
            },
        })
    }

    /// Constructs one item for `invoke_all(...)`: `batch_item(id = "...", spec = ..., kind = None)`.
    fn batch_item<'v>(
        #[starlark(require = named)] id: &str,
        #[starlark(require = named)] spec: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] kind: NoneOr<SymbolOrEnum>,
        heap: starlark::values::Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        if id.trim().is_empty() {
            bail!("batch_item `id` must not be empty");
        }
        let kind_val = match kind.into_option() {
            Some(k) => heap.alloc_str(&k.0).to_value(),
            None => Value::new_none(),
        };
        let mut dict = starlark::collections::SmallMap::with_capacity(3);
        dict.insert_hashed(
            heap.alloc_str("id").get_hashed(),
            heap.alloc_str(id).to_value(),
        );
        dict.insert_hashed(heap.alloc_str("kind").get_hashed(), kind_val);
        dict.insert_hashed(heap.alloc_str("spec").get_hashed(), spec);
        Ok(heap.alloc(starlark::values::dict::AllocDict(dict)))
    }

    /// Declares a typed child `StateChart` invocation started on state entry and cancelled on exit.
    fn invoke_statechart<'v>(
        #[starlark(require = named)] chart: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] id: NoneOr<&str>,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] budget: NoneOr<&StarlarkBudget>,
        #[starlark(require = named, default = NoneOr::None)] max_depth: NoneOr<i32>,
        #[starlark(require = named, default = NoneOr::None)] on_done: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] on_final: NoneOr<
            UnpackDictEntries<StateIdOrStr, InvokeOutcomesInput<'v>>,
        >,
        #[starlark(require = named, default = NoneOr::None)] on_error: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        #[starlark(require = named, default = false)] auto_forward: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkInvoke<'v>> {
        build_invoke_statechart(
            chart,
            id.into_option(),
            input,
            budget.into_option(),
            max_depth.into_option(),
            on_done.into_option(),
            on_final.into_option(),
            on_error.into_option(),
            auto_forward,
            capture_user_span(eval),
        )
    }

    /// Builds a child `StateChart` specification dict for dynamic fan-out via `invoke_all` / `batch_item`.
    fn statechart_spec<'v>(
        #[starlark(require = named)] chart: Value<'v>,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] budget: NoneOr<&StarlarkBudget>,
        #[starlark(require = named, default = NoneOr::None)] max_depth: NoneOr<i32>,
        heap: starlark::values::Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        build_statechart_spec(chart, input, budget.into_option(), max_depth.into_option(), heap)
    }

    /// Extracts a child `StateChart`'s terminal output from a `done.invoke.<id>` event (or `invoke_all` item),
    /// optionally instantiating and validating it as `record_type`.
    fn statechart_output<'v>(
        #[starlark(require = pos)] event: Value<'v>,
        #[starlark(require = pos, default = NoneOr::None)] record_type: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        extract_statechart_output(event, record_type.into_option(), eval)
    }

    /// Extracts the terminal `StateId` string reached by an invoked child `StateChart`.
    fn statechart_final_state<'v>(
        #[starlark(require = pos)] event: Value<'v>,
    ) -> anyhow::Result<String> {
        extract_statechart_final_state(event)
    }

    /// Declares a bounded-concurrency fan-out/fan-in invocation over `exec`, `http`, `mcp`, or `statechart` items.
    fn invoke_all<'v>(
        #[starlark(require = named)] items: BatchItemsInput<'v>,
        #[starlark(require = named, default = NoneOr::None)] id: NoneOr<&str>,
        #[starlark(require = named, default = 4)] max_concurrency: i32,
        #[starlark(require = named, default = NoneOr::None)] on_done: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] on_error: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkInvoke<'v>> {
        if max_concurrency <= 0 {
            bail!("invoke_all `max_concurrency` must be > 0");
        }
        let id_opt = id.into_option();
        if let Some(explicit_id) = id_opt
            && explicit_id.trim().is_empty()
        {
            bail!("invoke_all `id` must not be empty");
        }
        let span = capture_user_span(eval);
        let items_input = unpack_invoke_input_value(items.0)?;
        let input_data = InvokeInputGen::Object(vec![
            ("items".to_owned(), items_input),
            (
                "max_concurrency".to_owned(),
                InvokeInputGen::Json(JsonHolder(serde_json::json!(max_concurrency))),
            ),
        ]);
        let mut on_done_outcomes = on_done.into_option().map(|o| o.0).unwrap_or_default();
        let mut on_error_outcomes = on_error.into_option().map(|o| o.0).unwrap_or_default();
        stamp_outcome_spans(&mut on_done_outcomes, &span);
        stamp_outcome_spans(&mut on_error_outcomes, &span);
        Ok(StarlarkInvoke {
            data: InvokeDataGen {
                id: id_opt.map(str::to_owned),
                src: crate::stdlib::BUILTIN_BATCH_SERVICE.to_owned(),
                input: input_data,
                on_done: on_done_outcomes,
                on_error: on_error_outcomes,
                auto_forward: false,
                branch_name: None,
                span,
            },
        })
    }

    /// Declares an atomic leaf state node.
    fn state<'v>(
        #[starlark(require = named, default = UnpackList::default())] on: UnpackList<
            &StarlarkTransition<'v>,
        >,
        #[starlark(require = named, default = InvokeOutcomesInput::default())]
        always: InvokeOutcomesInput<'v>,
        #[starlark(require = named, default = OneOrManyAfter::default())] after: OneOrManyAfter<
            'v,
        >,
        #[starlark(require = named, default = OneOrManyInvoke::default())]
        invoke: OneOrManyInvoke<'v>,
        #[starlark(require = named, default = UnpackList::default())] entry: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] exit: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] tags: UnpackList<
            SymbolOrEnum,
        >,
        #[starlark(require = named)] meta: Option<Value<'v>>,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkStateNode<'v>> {
        let span = capture_user_span(eval);
        let mut always_outcomes = always.0;
        stamp_outcome_spans(&mut always_outcomes, &span);
        Ok(StarlarkStateNode {
            data: StateNodeDataGen {
                kind: NodeKindDataGen::Atomic,
                entry: entry.items.into_iter().map(|a| a.0).collect(),
                exit: exit.items.into_iter().map(|a| a.0).collect(),
                on: on
                    .items
                    .into_iter()
                    .map(|t| clone_transition_to_value(&t.data))
                    .collect(),
                always: always_outcomes,
                after: after.0,
                invoke: invoke.0,
                on_done: Vec::new(),
                output: None,
                output_fn: None,
                output_record_value: None,
                output_type: None,
                tags: tags.items.into_iter().map(|t| t.0).collect(),
                meta: unpack_optional_meta(meta)?,
                description: description.map(str::to_owned),
                span,
            },
        })
    }

    /// Declares a hierarchical compound state containing nested substates and an initial child.
    fn compound_state<'v>(
        #[starlark(require = named)] initial: &StarlarkStateId,
        #[starlark(require = named)] states: UnpackDictEntries<
            &'v StarlarkStateId,
            &'v StarlarkStateNode<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] on: UnpackList<
            &StarlarkTransition<'v>,
        >,
        #[starlark(require = named, default = InvokeOutcomesInput::default())]
        always: InvokeOutcomesInput<'v>,
        #[starlark(require = named, default = OneOrManyAfter::default())] after: OneOrManyAfter<
            'v,
        >,
        #[starlark(require = named, default = OneOrManyInvoke::default())]
        invoke: OneOrManyInvoke<'v>,
        #[starlark(require = named, default = InvokeOutcomesInput::default())]
        on_done: InvokeOutcomesInput<'v>,
        #[starlark(require = named, default = UnpackList::default())] entry: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] exit: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] tags: UnpackList<
            SymbolOrEnum,
        >,
        #[starlark(require = named)] meta: Option<Value<'v>>,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkStateNode<'v>> {
        let span = capture_user_span(eval);
        let children = states
            .entries
            .into_iter()
            .map(|(k, v)| (k.0.0.clone(), clone_node_to_value(&v.data)))
            .collect();
        let mut always_outcomes = always.0;
        let mut on_done_outcomes = on_done.0;
        stamp_outcome_spans(&mut always_outcomes, &span);
        stamp_outcome_spans(&mut on_done_outcomes, &span);

        Ok(StarlarkStateNode {
            data: StateNodeDataGen {
                kind: NodeKindDataGen::Compound {
                    initial: initial.0.0.clone(),
                    children,
                },
                entry: entry.items.into_iter().map(|a| a.0).collect(),
                exit: exit.items.into_iter().map(|a| a.0).collect(),
                on: on
                    .items
                    .into_iter()
                    .map(|t| clone_transition_to_value(&t.data))
                    .collect(),
                always: always_outcomes,
                after: after.0,
                invoke: invoke.0,
                on_done: on_done_outcomes,
                output: None,
                output_fn: None,
                output_record_value: None,
                output_type: None,
                tags: tags.items.into_iter().map(|t| t.0).collect(),
                meta: unpack_optional_meta(meta)?,
                description: description.map(str::to_owned),
                span,
            },
        })
    }

    /// Declares an orthogonal parallel state where all child regions are active simultaneously.
    /// `on_done` fires automatically once every child region reaches a `final_state`.
    ///
    /// Pass full child regions via `states = { S.a: compound_state(...), ... }`, or pass
    /// single-invoke regions concisely via `branches = { "a": invoke_agent(...), ... }` which
    /// synthesizes `<branch> { <branch>_run -> <branch>_done }` automatically.
    fn parallel_state<'v>(
        #[starlark(require = named)] states: Option<
            UnpackDictEntries<&'v StarlarkStateId, &'v StarlarkStateNode<'v>>,
        >,
        #[starlark(require = named)] branches: Option<
            UnpackDictEntries<SymbolOrEnum, &'v StarlarkInvoke<'v>>,
        >,
        #[starlark(require = named, default = UnpackList::default())] on: UnpackList<
            &StarlarkTransition<'v>,
        >,
        #[starlark(require = named, default = InvokeOutcomesInput::default())]
        always: InvokeOutcomesInput<'v>,
        #[starlark(require = named, default = OneOrManyAfter::default())] after: OneOrManyAfter<
            'v,
        >,
        #[starlark(require = named, default = OneOrManyInvoke::default())]
        invoke: OneOrManyInvoke<'v>,
        #[starlark(require = named, default = InvokeOutcomesInput::default())]
        on_done: InvokeOutcomesInput<'v>,
        #[starlark(require = named, default = NoneOr::None)]
        on_error: NoneOr<InvokeOutcomesInput<'v>>,
        #[starlark(require = named, default = UnpackList::default())] entry: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] exit: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] tags: UnpackList<
            SymbolOrEnum,
        >,
        #[starlark(require = named)] meta: Option<Value<'v>>,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkStateNode<'v>> {
        let span = capture_user_span(eval);
        let mut children: Vec<(String, StateNodeDataGen<Value<'v>>)> = Vec::new();
        let mut seen: IndexSet<String> = IndexSet::new();
        let default_on_error = on_error.into_option().map(|o| o.0);

        if let Some(states_entries) = states {
            for (k, v) in states_entries.entries {
                if !seen.insert(k.0.0.clone()) {
                    bail!("duplicate parallel region `{}`", k.0.0);
                }
                children.push((k.0.0.clone(), clone_node_to_value(&v.data)));
            }
        }

        if let Some(branch_entries) = branches {
            for (name, inv) in branch_entries.entries {
                let branch = name.0.trim().to_owned();
                if branch.is_empty() {
                    bail!("parallel_state `branches` key must not be empty");
                }
                if !seen.insert(branch.clone()) {
                    bail!("duplicate parallel region `{branch}`");
                }
                let run_id = format!("{branch}_run");
                let done_id = format!("{branch}_done");

                let mut cloned_inv = clone_invoke_to_value(&inv.data);
                cloned_inv.branch_name = Some(branch.clone());
                let inv_span = cloned_inv.span.clone();
                if cloned_inv.on_done.is_empty() {
                    cloned_inv.on_done.push(OutcomeDataGen {
                        targets: vec![done_id.clone()],
                        guard: None,
                        actions: Vec::new(),
                        assign: None,
                        reenter: false,
                        description: None,
                        span: inv_span.clone(),
                    });
                } else {
                    for out in &mut cloned_inv.on_done {
                        if out.targets.is_empty() {
                            out.targets.push(done_id.clone());
                        }
                    }
                }
                if cloned_inv.on_error.is_empty() {
                    if let Some(fallback_errs) = &default_on_error {
                        for out in fallback_errs {
                            let mut cloned_out = crate::types::clone_outcome_to_value(out);
                            if cloned_out.targets.is_empty() {
                                cloned_out.targets.push(done_id.clone());
                            }
                            if cloned_out.span.0.is_none() {
                                cloned_out.span = span.clone();
                            }
                            cloned_inv.on_error.push(cloned_out);
                        }
                    } else {
                        cloned_inv.on_error.push(OutcomeDataGen {
                            targets: vec![done_id.clone()],
                            guard: None,
                            actions: Vec::new(),
                            assign: None,
                            reenter: false,
                            description: None,
                            span: inv_span.clone(),
                        });
                    }
                } else {
                    for out in &mut cloned_inv.on_error {
                        if out.targets.is_empty() {
                            out.targets.push(done_id.clone());
                        }
                    }
                }

                let run_node = StateNodeDataGen {
                    kind: NodeKindDataGen::Atomic,
                    entry: Vec::new(),
                    exit: Vec::new(),
                    on: Vec::new(),
                    always: Vec::new(),
                    after: Vec::new(),
                    invoke: vec![cloned_inv],
                    on_done: Vec::new(),
                    output: None,
                    output_fn: None,
                    output_record_value: None,
                    output_type: None,
                    tags: Vec::new(),
                    meta: None,
                    description: None,
                    span: inv_span.clone(),
                };
                let done_node = StateNodeDataGen {
                    kind: NodeKindDataGen::Final,
                    entry: Vec::new(),
                    exit: Vec::new(),
                    on: Vec::new(),
                    always: Vec::new(),
                    after: Vec::new(),
                    invoke: Vec::new(),
                    on_done: Vec::new(),
                    output: None,
                    output_fn: None,
                    output_record_value: None,
                    output_type: None,
                    tags: Vec::new(),
                    meta: None,
                    description: None,
                    span: span.clone(),
                };
                let region_node = StateNodeDataGen {
                    kind: NodeKindDataGen::Compound {
                        initial: run_id.clone(),
                        children: vec![(run_id, run_node), (done_id, done_node)],
                    },
                    entry: Vec::new(),
                    exit: Vec::new(),
                    on: Vec::new(),
                    always: Vec::new(),
                    after: Vec::new(),
                    invoke: Vec::new(),
                    on_done: Vec::new(),
                    output: None,
                    output_fn: None,
                    output_record_value: None,
                    output_type: None,
                    tags: Vec::new(),
                    meta: None,
                    description: None,
                    span: if inv_span.0.is_some() {
                        inv_span
                    } else {
                        span.clone()
                    },
                };
                children.push((branch, region_node));
            }
        }

        if children.is_empty() {
            bail!("parallel_state(...) requires at least one entry in `states` or `branches`");
        }

        let mut always_outcomes = always.0;
        let mut on_done_outcomes = on_done.0;
        stamp_outcome_spans(&mut always_outcomes, &span);
        stamp_outcome_spans(&mut on_done_outcomes, &span);

        Ok(StarlarkStateNode {
            data: StateNodeDataGen {
                kind: NodeKindDataGen::Parallel { children },
                entry: entry.items.into_iter().map(|a| a.0).collect(),
                exit: exit.items.into_iter().map(|a| a.0).collect(),
                on: on
                    .items
                    .into_iter()
                    .map(|t| clone_transition_to_value(&t.data))
                    .collect(),
                always: always_outcomes,
                after: after.0,
                invoke: invoke.0,
                on_done: on_done_outcomes,
                output: None,
                output_fn: None,
                output_record_value: None,
                output_type: None,
                tags: tags.items.into_iter().map(|t| t.0).collect(),
                meta: unpack_optional_meta(meta)?,
                description: description.map(str::to_owned),
                span,
            },
        })
    }

    /// Declares a terminal final state node (with optional static or dynamic typed `output`).
    fn final_state<'v>(
        #[starlark(require = named, default = UnpackList::default())] entry: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named, default = UnpackList::default())] exit: UnpackList<
            ActionInput<'v>,
        >,
        #[starlark(require = named)] output: Option<Value<'v>>,
        #[starlark(require = named)] output_type: Option<Value<'v>>,
        #[starlark(require = named, default = UnpackList::default())] tags: UnpackList<
            SymbolOrEnum,
        >,
        #[starlark(require = named)] meta: Option<Value<'v>>,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkStateNode<'v>> {
        let explicit_output_type = match output_type {
            Some(v) if !v.is_none() => {
                // Validate that `output_type` is a Starlark `record(...)` constructor.
                parse_record_schema_value(v, eval.heap())?;
                Some(v)
            }
            _ => None,
        };

        let mut static_output = None;
        let mut output_fn = None;
        let mut output_record_value = None;
        if let Some(val) = output
            && !val.is_none()
        {
            if Record::from_value(val).is_some() {
                static_output = Some(JsonHolder(value_to_plain_json(val, "final_state.output")?));
                output_record_value = Some(val);
            } else if EnumValue::from_value(val).is_none()
                && StarlarkCallable::<StarlarkCallableParamAny, FrozenValue>::unpack_value_impl(val)
                    .ok()
                    .flatten()
                    .is_some()
            {
                output_fn = Some(val);
            } else {
                static_output = Some(JsonHolder(value_to_plain_json(val, "final_state.output")?));
            }
        }

        Ok(StarlarkStateNode {
            data: StateNodeDataGen {
                kind: NodeKindDataGen::Final,
                entry: entry.items.into_iter().map(|a| a.0).collect(),
                exit: exit.items.into_iter().map(|a| a.0).collect(),
                on: Vec::new(),
                always: Vec::new(),
                after: Vec::new(),
                invoke: Vec::new(),
                on_done: Vec::new(),
                output: static_output,
                output_fn,
                output_record_value,
                output_type: explicit_output_type,
                tags: tags.items.into_iter().map(|t| t.0).collect(),
                meta: unpack_optional_meta(meta)?,
                description: description.map(str::to_owned),
                span: capture_user_span(eval),
            },
        })
    }

    /// Declares a Harel shallow history (`H`) pseudo-state inside a `compound_state`.
    fn shallow_history<'v>(
        #[starlark(require = named)] target: Option<&StarlarkStateId>,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkStateNode<'v>> {
        Ok(StarlarkStateNode {
            data: StateNodeDataGen {
                kind: NodeKindDataGen::History {
                    deep: false,
                    default_target: target.map(|t| t.0.0.clone()),
                },
                entry: Vec::new(),
                exit: Vec::new(),
                on: Vec::new(),
                always: Vec::new(),
                after: Vec::new(),
                invoke: Vec::new(),
                on_done: Vec::new(),
                output: None,
                output_fn: None,
                output_record_value: None,
                output_type: None,
                tags: Vec::new(),
                meta: None,
                description: description.map(str::to_owned),
                span: capture_user_span(eval),
            },
        })
    }

    /// Declares a Harel deep history (`H*`) pseudo-state inside a `compound_state`.
    fn deep_history<'v>(
        #[starlark(require = named)] target: Option<&StarlarkStateId>,
        #[starlark(require = named)] description: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkStateNode<'v>> {
        Ok(StarlarkStateNode {
            data: StateNodeDataGen {
                kind: NodeKindDataGen::History {
                    deep: true,
                    default_target: target.map(|t| t.0.0.clone()),
                },
                entry: Vec::new(),
                exit: Vec::new(),
                on: Vec::new(),
                always: Vec::new(),
                after: Vec::new(),
                invoke: Vec::new(),
                on_done: Vec::new(),
                output: None,
                output_fn: None,
                output_record_value: None,
                output_type: None,
                tags: Vec::new(),
                meta: None,
                description: description.map(str::to_owned),
                span: capture_user_span(eval),
            },
        })
    }

    /// Declares an optional token and/or USD cost budget for a `statechart(...)`.
    ///
    /// Note: token and cost reporting is always enabled even without a `budget(...)`.
    fn budget(
        #[starlark(require = named, default = NoneOr::None)] max_tokens: NoneOr<i64>,
        #[starlark(require = named, default = NoneOr::None)] max_input_tokens: NoneOr<i64>,
        #[starlark(require = named, default = NoneOr::None)] max_output_tokens: NoneOr<i64>,
        #[starlark(require = named, default = NoneOr::None)] max_cost_usd: NoneOr<Value<'_>>,
        #[starlark(require = named, default = NoneOr::None)] warn_at_ratio: NoneOr<Value<'_>>,
        #[starlark(require = named, default = "fail")] on_exceeded: &str,
        #[starlark(require = named, default = false)] require_pricing: bool,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> anyhow::Result<StarlarkBudget> {
        let to_pos_u64 = |opt: NoneOr<i64>, label: &str| -> anyhow::Result<Option<u64>> {
            match opt.into_option() {
                None => Ok(None),
                Some(v) if v > 0 => Ok(Some(u64::try_from(v).unwrap_or(0))),
                Some(v) => bail!("budget `{label}` must be > 0, got {v}"),
            }
        };
        let to_opt_f64 = |opt: NoneOr<Value<'_>>, label: &str| -> anyhow::Result<Option<f64>> {
            match opt.into_option() {
                None => Ok(None),
                Some(v) if v.is_none() => Ok(None),
                Some(v) => {
                    let j = v.to_json_value()?;
                    let Some(f) = j.as_f64() else {
                        bail!("budget `{label}` must be a number, got `{}`", v.get_type());
                    };
                    Ok(Some(f))
                }
            }
        };
        let action = starness_ir::BudgetExceededAction::parse_str(on_exceeded).ok_or_else(|| {
            anyhow::anyhow!(
                "budget `on_exceeded` must be `fail` or `event`, got `{on_exceeded}`"
            )
        })?;
        let def = starness_ir::BudgetDef {
            max_tokens: to_pos_u64(max_tokens, "max_tokens")?,
            max_input_tokens: to_pos_u64(max_input_tokens, "max_input_tokens")?,
            max_output_tokens: to_pos_u64(max_output_tokens, "max_output_tokens")?,
            max_cost_usd: to_opt_f64(max_cost_usd, "max_cost_usd")?,
            warn_at_ratio: to_opt_f64(warn_at_ratio, "warn_at_ratio")?,
            on_exceeded: action,
            require_pricing,
        };
        def.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(StarlarkBudget {
            inner: def,
            span: capture_user_span(eval).0,
        })
    }

    /// Constructs and validates a complete Harel statechart.
    fn statechart<'v>(
        #[starlark(require = named)] id: &str,
        #[starlark(require = named)] initial: &StarlarkStateId,
        #[starlark(require = named)] states: UnpackDictEntries<
            &'v StarlarkStateId,
            &'v StarlarkStateNode<'v>,
        >,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named)] events: Option<UnpackDictEntries<SymbolOrEnum, Value<'v>>>,
        #[starlark(require = named)] context: Option<Value<'v>>,
        #[starlark(require = named)] output: Option<Value<'v>>,
        #[starlark(require = named)] description: Option<&str>,
        #[starlark(require = named)] budget: Option<&StarlarkBudget>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkMachine<'v>> {
        build_statechart_dsl(
            id,
            initial,
            states,
            input,
            events,
            context,
            output,
            description,
            budget.map(|b| b.inner.clone()),
            budget.and_then(|b| b.span.clone()),
            capture_user_span(eval).0,
            eval.heap(),
        )
    }

    /// Backwards-compatible alias for `statechart(...)`.
    fn machine<'v>(
        #[starlark(require = named)] id: &str,
        #[starlark(require = named)] initial: &StarlarkStateId,
        #[starlark(require = named)] states: UnpackDictEntries<
            &'v StarlarkStateId,
            &'v StarlarkStateNode<'v>,
        >,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named)] events: Option<UnpackDictEntries<SymbolOrEnum, Value<'v>>>,
        #[starlark(require = named)] context: Option<Value<'v>>,
        #[starlark(require = named)] output: Option<Value<'v>>,
        #[starlark(require = named)] description: Option<&str>,
        #[starlark(require = named)] budget: Option<&StarlarkBudget>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkMachine<'v>> {
        build_statechart_dsl(
            id,
            initial,
            states,
            input,
            events,
            context,
            output,
            description,
            budget.map(|b| b.inner.clone()),
            budget.and_then(|b| b.span.clone()),
            capture_user_span(eval).0,
            eval.heap(),
        )
    }

    /// Declares a turn-scoped MCP artifact/write tool validated against a Starlark `record(...)`.
    fn artifact_tool<'v>(
        name: &str,
        #[starlark(require = named)] schema: Value<'v>,
        #[starlark(require = named, default = "")] description: &str,
        #[starlark(require = named)] mode: Option<SymbolOrEnum>,
        #[starlark(require = named, default = true)] required: bool,
        #[starlark(require = named, default = NoneOr::None)] validate: NoneOr<
            StarlarkCallable<'v, (FrozenValue, FrozenValue), NoneOr<String>>,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkAgentTool<'v>> {
        build_artifact_tool(name, schema, description, mode, required, validate, eval)
    }

    /// Declares a turn-scoped MCP read-only query tool backed by a pure Starlark function.
    fn read_tool<'v>(
        name: &str,
        #[starlark(require = named)] handler: StarlarkCallable<
            'v,
            StarlarkCallableParamAny,
            FrozenValue,
        >,
        #[starlark(require = named, default = "")] description: &str,
        #[starlark(require = named, default = NoneOr::None)] schema: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkAgentTool<'v>> {
        build_read_tool(name, handler, description, schema, eval)
    }

    /// Returns a shallow-updated copy of a `record` or `dict` with only the specified fields changed
    /// (similar to Python's `dataclasses.replace(ctx, field = val)`).
    fn update<'v>(
        #[starlark(require = pos)] target: Value<'v>,
        #[starlark(kwargs)] kwargs: UnpackDictEntries<&'v str, Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        update_record_or_dict(target, kwargs.entries, eval)
    }

    /// Extracts a validated turn artifact from an `on_done` event (`event["output"]["artifacts"][name]`)
    /// and instantiates it as `schema` (`record(...)`).
    fn artifact<'v>(
        event: Value<'v>,
        name: &str,
        schema: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        extract_single_artifact(event, name, schema, eval)
    }

    /// Extracts an `append`-mode list of turn artifacts (`event["output"]["artifacts"][name]`)
    /// and instantiates each item as `schema` (`record(...)`).
    fn artifact_list<'v>(
        event: Value<'v>,
        name: &str,
        schema: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        extract_artifact_list(event, name, schema, eval)
    }
}

#[starlark_module]
fn register_builtin_hooks(builder: &mut GlobalsBuilder) {
    fn __starness_invoke_statechart__<'v>(
        #[starlark(require = named)] chart: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] id: NoneOr<&str>,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] budget: NoneOr<&StarlarkBudget>,
        #[starlark(require = named, default = NoneOr::None)] max_depth: NoneOr<i32>,
        #[starlark(require = named, default = NoneOr::None)] on_done: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] on_final: NoneOr<
            UnpackDictEntries<StateIdOrStr, InvokeOutcomesInput<'v>>,
        >,
        #[starlark(require = named, default = NoneOr::None)] on_error: NoneOr<
            InvokeOutcomesInput<'v>,
        >,
        #[starlark(require = named, default = false)] auto_forward: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkInvoke<'v>> {
        build_invoke_statechart(
            chart,
            id.into_option(),
            input,
            budget.into_option(),
            max_depth.into_option(),
            on_done.into_option(),
            on_final.into_option(),
            on_error.into_option(),
            auto_forward,
            capture_user_span(eval),
        )
    }

    fn __starness_statechart_spec__<'v>(
        #[starlark(require = named)] chart: Value<'v>,
        #[starlark(require = named)] input: Option<Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] budget: NoneOr<&StarlarkBudget>,
        #[starlark(require = named, default = NoneOr::None)] max_depth: NoneOr<i32>,
        heap: starlark::values::Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        build_statechart_spec(chart, input, budget.into_option(), max_depth.into_option(), heap)
    }

    fn __starness_statechart_output__<'v>(
        #[starlark(require = pos)] event: Value<'v>,
        #[starlark(require = pos, default = NoneOr::None)] record_type: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        extract_statechart_output(event, record_type.into_option(), eval)
    }

    fn __starness_statechart_final_state__<'v>(
        #[starlark(require = pos)] event: Value<'v>,
    ) -> anyhow::Result<String> {
        extract_statechart_final_state(event)
    }

    fn __starness_artifact_tool__<'v>(
        name: &str,
        #[starlark(require = named)] schema: Value<'v>,
        #[starlark(require = named, default = "")] description: &str,
        #[starlark(require = named)] mode: Option<SymbolOrEnum>,
        #[starlark(require = named, default = true)] required: bool,
        #[starlark(require = named, default = NoneOr::None)] validate: NoneOr<
            StarlarkCallable<'v, (FrozenValue, FrozenValue), NoneOr<String>>,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkAgentTool<'v>> {
        build_artifact_tool(name, schema, description, mode, required, validate, eval)
    }

    fn __starness_read_tool__<'v>(
        name: &str,
        #[starlark(require = named)] handler: StarlarkCallable<
            'v,
            StarlarkCallableParamAny,
            FrozenValue,
        >,
        #[starlark(require = named, default = "")] description: &str,
        #[starlark(require = named, default = NoneOr::None)] schema: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<StarlarkAgentTool<'v>> {
        build_read_tool(name, handler, description, schema, eval)
    }

    fn __starness_artifact__<'v>(
        event: Value<'v>,
        name: &str,
        schema: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        extract_single_artifact(event, name, schema, eval)
    }

    fn __starness_artifact_list__<'v>(
        event: Value<'v>,
        name: &str,
        schema: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        extract_artifact_list(event, name, schema, eval)
    }

    fn __starness_secret__(
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named)] source: Option<SymbolOrEnum>,
        #[starlark(require = named, default = "starness")] service: &str,
        #[starlark(require = named, default = "")] prefix: &str,
        #[starlark(require = named, default = false)] optional: bool,
        eval: &mut Evaluator<'_, '_, '_>,
    ) -> anyhow::Result<StarlarkSecret> {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            bail!("secret `name` must not be empty");
        }
        let trimmed_service = service.trim();
        if trimmed_service.is_empty() {
            bail!("secret `service` must not be empty");
        }
        let normalized_source = match source.as_ref() {
            Some(s) => SecretSource::parse(&s.0).map_err(|e| anyhow::anyhow!("{e}"))?,
            None => SecretSource::Env,
        };
        Ok(StarlarkSecret {
            source: normalized_source,
            name: trimmed_name.to_owned(),
            service: trimmed_service.to_owned(),
            prefix: prefix.to_owned(),
            optional,
            span: capture_user_span(eval).0,
        })
    }

    fn __starness_test_suite__<'v>(
        #[starlark(require = named)] machine: Value<'v>,
        #[starlark(require = named)] stubs: Value<'v>,
        #[starlark(require = named)] scenarios: Value<'v>,
    ) -> anyhow::Result<crate::testing::StarlarkTestSuite<'v>> {
        crate::testing::build_and_validate_test_suite(machine, stubs, scenarios)
    }

    #[allow(clippy::too_many_arguments)]
    fn __starness_eval_suite__<'v>(
        #[starlark(require = named)] machine: Value<'v>,
        #[starlark(require = named)] dataset: Value<'v>,
        #[starlark(require = named)] trials: i32,
        #[starlark(require = named)] concurrency: i32,
        #[starlark(require = named)] max_cost_usd: Value<'v>,
        #[starlark(require = named)] trial_max_cost_usd: Value<'v>,
        #[starlark(require = named)] max_transitions: i32,
        #[starlark(require = named)] graders: Value<'v>,
        #[starlark(require = named)] name: Value<'v>,
    ) -> anyhow::Result<crate::eval::StarlarkEvalSuite<'v>> {
        crate::eval::build_and_validate_eval_suite(crate::eval::EvalSuiteArgs {
            machine,
            dataset,
            trials,
            concurrency,
            max_cost_usd,
            trial_max_cost_usd,
            max_transitions,
            graders,
            name,
        })
    }

    fn __starness_derive_llm_schema__<'v>(
        #[starlark(require = pos)] schema: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        derive_llm_schema_in_eval(schema, eval)
    }

    fn __starness_llm_structured__<'v>(
        #[starlark(require = pos)] event: Value<'v>,
        #[starlark(require = pos, default = NoneOr::None)] schema: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        extract_llm_structured(event, schema.into_option(), eval)
    }

    fn __starness_default_decision_model__(
        #[starlark(require = pos)] provider: &str,
    ) -> anyhow::Result<String> {
        let prov = starness_ir::model::ProviderId::parse(provider);
        starness_ir::model::default_decision_model_for_provider(&prov)
            .map(str::to_owned)
            .ok_or_else(|| {
                anyhow::anyhow!("no default decision model registered for provider `{provider}`")
            })
    }
}

fn extract_statechart_id<'v>(chart: Value<'v>, fn_label: &str) -> anyhow::Result<String> {
    if let Some(m) = StarlarkMachine::from_value(chart) {
        return Ok(m.ir.0.id.clone());
    }
    if let Some(m) = chart.downcast_ref::<FrozenStarlarkMachine>() {
        return Ok(m.ir.0.id.clone());
    }
    bail!(
        "{fn_label} `chart` must be a `StateChart` (created via `statechart(...)`), got `{}`",
        chart.get_type()
    )
}

fn extract_statechart_final_ids<'v>(chart: Value<'v>) -> Vec<StateId> {
    if let Some(m) = StarlarkMachine::from_value(chart) {
        return m.ir.0.final_state_ids();
    }
    if let Some(m) = chart.downcast_ref::<FrozenStarlarkMachine>() {
        return m.ir.0.final_state_ids();
    }
    Vec::new()
}

fn build_invoke_statechart<'v>(
    chart: Value<'v>,
    id: Option<&str>,
    input: Option<Value<'v>>,
    budget: Option<&StarlarkBudget>,
    max_depth: Option<i32>,
    on_done: Option<InvokeOutcomesInput<'v>>,
    on_final: Option<UnpackDictEntries<StateIdOrStr, InvokeOutcomesInput<'v>>>,
    on_error: Option<InvokeOutcomesInput<'v>>,
    auto_forward: bool,
    span: SpanHolder,
) -> anyhow::Result<StarlarkInvoke<'v>> {
    let chart_id = extract_statechart_id(chart, "invoke_statechart")?;
    if let Some(explicit_id) = id
        && explicit_id.trim().is_empty()
    {
        bail!("invoke_statechart `id` must not be empty");
    }
    if let Some(depth) = max_depth
        && depth <= 0
    {
        bail!("invoke_statechart `max_depth` must be > 0, got {depth}");
    }

    let input_data = match input {
        Some(val) if !val.is_none() => unpack_invoke_input_value(val)?,
        _ => InvokeInputGen::Json(JsonHolder(serde_json::Value::Null)),
    };

    let mut entries = vec![
        ("chart".to_owned(), InvokeInputGen::StateChart(chart)),
        (
            INVOKE_STATECHART_REF_KEY.to_owned(),
            InvokeInputGen::Json(JsonHolder(serde_json::Value::String(chart_id.clone()))),
        ),
        ("input".to_owned(), input_data),
    ];
    if let Some(b) = budget {
        entries.push((
            "budget".to_owned(),
            InvokeInputGen::Json(JsonHolder(serde_json::to_value(&b.inner)?)),
        ));
    }
    if let Some(depth) = max_depth {
        entries.push((
            "max_depth".to_owned(),
            InvokeInputGen::Json(JsonHolder(serde_json::json!(depth))),
        ));
    }

    let mut on_done_outcomes = Vec::new();
    if let Some(final_map) = on_final {
        let valid_finals = extract_statechart_final_ids(chart);
        for (state_key, outcomes_input) in final_map.entries {
            let key_id = state_key.0;
            if !valid_finals.iter().any(|s| s == &key_id) {
                let valid_strs: Vec<&str> = valid_finals.iter().map(StateId::as_str).collect();
                let hint = starness_ir::did_you_mean(key_id.as_str(), valid_strs.iter().copied())
                    .map(|s| format!("; did you mean `{s}`?"))
                    .unwrap_or_default();
                bail!(
                    "invoke_statechart `on_final` key `{key_id}` is not a `final_state` of child statechart `{chart_id}` (valid final states: {}){hint}",
                    valid_strs.join(", ")
                );
            }
            for mut out in outcomes_input.0 {
                let final_guard = GuardExprGen::ChildFinalState(key_id.as_str().to_owned());
                out.guard = Some(match out.guard {
                    Some(existing) => GuardExprGen::AllOf(vec![final_guard, existing]),
                    None => final_guard,
                });
                on_done_outcomes.push(out);
            }
        }
    }
    if let Some(done) = on_done {
        on_done_outcomes.extend(done.0);
    }
    let mut on_error_outcomes = on_error.map(|o| o.0).unwrap_or_default();
    stamp_outcome_spans(&mut on_done_outcomes, &span);
    stamp_outcome_spans(&mut on_error_outcomes, &span);

    Ok(StarlarkInvoke {
        data: InvokeDataGen {
            id: id.map(str::to_owned),
            src: crate::stdlib::BUILTIN_STATECHART_SERVICE.to_owned(),
            input: InvokeInputGen::Object(entries),
            on_done: on_done_outcomes,
            on_error: on_error_outcomes,
            auto_forward,
            branch_name: None,
            span,
        },
    })
}

fn build_statechart_spec<'v>(
    chart: Value<'v>,
    input: Option<Value<'v>>,
    budget: Option<&StarlarkBudget>,
    max_depth: Option<i32>,
    heap: starlark::values::Heap<'v>,
) -> anyhow::Result<Value<'v>> {
    let chart_id = extract_statechart_id(chart, "statechart_spec")?;
    if let Some(depth) = max_depth
        && depth <= 0
    {
        bail!("statechart_spec `max_depth` must be > 0, got {depth}");
    }

    let mut dict = starlark::collections::SmallMap::with_capacity(4);
    dict.insert_hashed(
        heap.alloc_str(INVOKE_STATECHART_REF_KEY).get_hashed(),
        heap.alloc_str(&chart_id).to_value(),
    );
    dict.insert_hashed(
        heap.alloc_str("input").get_hashed(),
        input.unwrap_or_else(Value::new_none),
    );
    if let Some(b) = budget {
        let b_json = serde_json::to_value(&b.inner)?;
        dict.insert_hashed(
            heap.alloc_str("budget").get_hashed(),
            alloc_plain_json(&b_json, heap),
        );
    }
    if let Some(depth) = max_depth {
        dict.insert_hashed(
            heap.alloc_str("max_depth").get_hashed(),
            heap.alloc(depth),
        );
    }
    Ok(heap.alloc(starlark::values::dict::AllocDict(dict)))
}

fn unwrap_statechart_payload(ev_json: &serde_json::Value) -> &serde_json::Value {
    if let Some(out) = ev_json.get("output")
        && out.is_object()
        && out.get("final_state").is_some()
    {
        return out;
    }
    ev_json
}

fn extract_statechart_output<'v>(
    event: Value<'v>,
    record_type: Option<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Value<'v>> {
    let ev_json = event.to_json_value()?;
    let payload = unwrap_statechart_payload(&ev_json);
    let raw_opt = payload.get("output");
    let schema_ctor = record_type.filter(|s| !s.is_none());

    match (raw_opt, schema_ctor) {
        (None | Some(serde_json::Value::Null), Some(_)) => {
            bail!("missing terminal `output` in child statechart event")
        }
        (Some(raw), Some(ctor)) => instantiate_record_in_eval(ctor, raw, eval),
        (Some(raw), None) => Ok(alloc_plain_json(raw, eval.heap())),
        (None, None) => Ok(Value::new_none()),
    }
}

fn extract_statechart_final_state<'v>(event: Value<'v>) -> anyhow::Result<String> {
    let ev_json = event.to_json_value()?;
    let payload = unwrap_statechart_payload(&ev_json);
    payload
        .get("final_state")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("missing `final_state` in child statechart event"))
}

fn extract_llm_structured<'v>(
    event: Value<'v>,
    schema: Option<Value<'v>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Value<'v>> {
    let ev_json = event.to_json_value()?;
    let raw_opt = ev_json
        .get("output")
        .and_then(|o| o.get("structured"))
        .or_else(|| ev_json.get("structured"));
    let schema_ctor = schema.filter(|s| !s.is_none());

    match (raw_opt, schema_ctor) {
        (None | Some(serde_json::Value::Null), Some(_)) => {
            bail!("missing `structured` JSON output in LLM event")
        }
        (Some(raw), Some(ctor)) => instantiate_record_in_eval(ctor, raw, eval),
        (Some(raw), None) => Ok(alloc_plain_json(raw, eval.heap())),
        (None, None) => Ok(Value::new_none()),
    }
}

fn lookup_artifacts_map(
    event_json: &serde_json::Value,
) -> Option<&serde_json::Map<String, serde_json::Value>> {
    event_json
        .get("output")
        .and_then(|o| o.get("artifacts"))
        .and_then(serde_json::Value::as_object)
        .or_else(|| event_json.get("artifacts").and_then(serde_json::Value::as_object))
        .or_else(|| event_json.as_object())
}

fn extract_single_artifact<'v>(
    event: Value<'v>,
    name: &str,
    schema: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Value<'v>> {
    let ev_json = event.to_json_value()?;
    let raw = lookup_artifacts_map(&ev_json)
        .and_then(|m| m.get(name))
        .ok_or_else(|| anyhow::anyhow!("missing artifact `{name}` in event output"))?;
    instantiate_record_in_eval(schema, raw, eval)
}

fn extract_artifact_list<'v>(
    event: Value<'v>,
    name: &str,
    schema: Value<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Value<'v>> {
    let ev_json = event.to_json_value()?;
    let Some(raw) = lookup_artifacts_map(&ev_json).and_then(|m| m.get(name)) else {
        return Ok(eval.heap().alloc(AllocList(Vec::<Value<'v>>::new())));
    };
    let arr = raw
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("artifact `{name}` is not a list, got `{raw}`"))?;
    let mut items = Vec::with_capacity(arr.len());
    for item in arr {
        items.push(instantiate_record_in_eval(schema, item, eval)?);
    }
    Ok(eval.heap().alloc(AllocList(items)))
}

fn base_globals_builder() -> GlobalsBuilder {
    GlobalsBuilder::extended_by(&[
        LibraryExtension::EnumType,
        LibraryExtension::RecordType,
        LibraryExtension::Typing,
        LibraryExtension::StructType,
        LibraryExtension::NamespaceType,
        LibraryExtension::Json,
    ])
}

/// Builds the public Starlark globals for user `.star` modules (excludes internal `__starness_*__` hooks).
pub fn chart_globals() -> Globals {
    base_globals_builder().with(register_dsl).build()
}

/// Builds Starlark globals for internal `@starness/*` virtual modules, including `__starness_*__` hooks.
pub fn builtin_module_globals() -> Globals {
    base_globals_builder()
        .with(register_dsl)
        .with(register_builtin_hooks)
        .build()
}

/// Returns the Starlark dialect with static typechecking enabled.
pub fn chart_dialect() -> Dialect {
    Dialect {
        enable_types: DialectTypes::Enable,
        ..Dialect::Extended
    }
}

fn build_statechart_dsl<'v>(
    id: &str,
    initial: &StarlarkStateId,
    states: UnpackDictEntries<&'v StarlarkStateId, &'v StarlarkStateNode<'v>>,
    input: Option<Value<'v>>,
    events: Option<UnpackDictEntries<SymbolOrEnum, Value<'v>>>,
    context: Option<Value<'v>>,
    output: Option<Value<'v>>,
    description: Option<&str>,
    budget: Option<starness_ir::BudgetDef>,
    budget_span: Option<SourceSpan>,
    machine_span: Option<SourceSpan>,
    heap: starlark::values::Heap<'v>,
) -> anyhow::Result<StarlarkMachine<'v>> {
    let input_record_type = match input {
        Some(val) if !val.is_none() => {
            parse_record_schema_value(val, heap).map_err(|e| {
                anyhow::anyhow!("statechart `input` must be a `record(...)` type constructor: {e:#}")
            })?;
            Some(val)
        }
        _ => None,
    };

    let mut event_payload_types: Vec<(String, Option<Value<'v>>)> = Vec::new();
    if let Some(ev_entries) = events {
        for (ev_key, val) in ev_entries.entries {
            let ev_name = ev_key.0;
            if val.is_none() {
                event_payload_types.push((ev_name, None));
                continue;
            }
            parse_record_schema_value(val, heap).map_err(|e| {
                anyhow::anyhow!(
                    "statechart `events[{ev_name:?}]` must be a `record(...)` type constructor or `None`: {e:#}"
                )
            })?;
            event_payload_types.push((ev_name, Some(val)));
        }
    }

    let (context_json, secret_errors, initial_record_context, context_init_callable) =
        match (input_record_type, context) {
            (Some(_), Some(val)) if !val.is_none() => {
                let is_callable = StarlarkCallable::<StarlarkCallableParamAny, FrozenValue>::unpack_value_impl(val)
                    .ok()
                    .flatten()
                    .is_some();
                if is_callable {
                    (serde_json::json!({}), Vec::new(), None, Some(val))
                } else {
                    bail!(
                        "statechart `context` must be a callable `lambda inp: Ctx(...)` when `input` is declared, got `{}`",
                        val.get_type()
                    );
                }
            }
            (Some(_), None) => (serde_json::json!({}), Vec::new(), None, None),
            (Some(_), Some(_)) => (serde_json::json!({}), Vec::new(), None, None),
            (None, Some(val)) if !val.is_none() => {
                let is_record = Record::from_value(val).is_some();
                let (json, secrets) = value_to_plain_json_with_secrets(val, "context")?;
                if !json.is_object() {
                    bail!(
                        "statechart `context` must be a dict or record, got `{}`",
                        val.get_type()
                    );
                }
                (json, secrets, is_record.then_some(val), None)
            }
            (None, _) => (serde_json::json!({}), Vec::new(), None, None),
        };

    let entries = states
        .entries
        .into_iter()
        .map(|(k, v)| (k.0.clone(), clone_node_to_value(&v.data)))
        .collect();

    match build_and_validate_machine(
        id.to_owned(),
        initial.0.clone(),
        context_json,
        initial_record_context,
        input_record_type,
        event_payload_types,
        context_init_callable,
        unpack_optional_json(output)?.map(|j| j.0),
        description.map(str::to_owned),
        budget,
        machine_span,
        budget_span,
        secret_errors,
        entries,
    ) {
        Ok(machine) => Ok(machine),
        Err(report) => Err(anyhow::Error::new(report)),
    }
}
