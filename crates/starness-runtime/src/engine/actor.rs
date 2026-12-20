use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use starness_ir::EffectSpec;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::clock::{EngineClock, RealClock};
use super::host::{ChartEngineHost, origin_to_value};
use super::step::{Engine, extract_fatal_abort};
use super::types::{
    ActorView, ChildId, EngineEvent, EngineSnapshot, InvokeSpec, InvokeToken, IrGraph,
    MachineStatus, NodeId, SpawnSpec, StepEffects, StepReport,
};
use crate::ChartRuntimeError;
use crate::trace::{BudgetEventSink, TraceEvent, TraceEventInfo, TraceHub};

enum ActorCommand {
    Send {
        event: EngineEvent,
        reply: oneshot::Sender<Result<(), ChartRuntimeError>>,
    },
    Dispatch {
        event: EngineEvent,
    },
    Snapshot {
        reply: oneshot::Sender<EngineSnapshot>,
    },
    FireDueTimers {
        reply: oneshot::Sender<usize>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
}

/// Lightweight fire-and-forget mailbox handle for live parent↔child actor messaging.
#[derive(Clone)]
pub struct ActorMailbox {
    cmd_tx: mpsc::UnboundedSender<ActorCommand>,
}

impl ActorMailbox {
    pub fn send(&self, event: EngineEvent) -> bool {
        self.cmd_tx.send(ActorCommand::Dispatch { event }).is_ok()
    }
}

/// Entry stored in a parent actor's live child mailbox registry.
#[derive(Clone)]
pub struct ChildMailboxEntry {
    pub mailbox: ActorMailbox,
    pub auto_forward: bool,
}

/// Shared registry of active invoked and dynamically spawned child actor mailboxes.
pub type ChildMailboxMap = Arc<Mutex<HashMap<String, ChildMailboxEntry>>>;

pub(crate) struct ActorSender {
    tx: mpsc::UnboundedSender<ActorCommand>,
    budget_tx: mpsc::UnboundedSender<EngineEvent>,
}

impl ActorSender {
    pub(crate) fn budget_event_sink(&self) -> BudgetEventSink {
        let tx = self.budget_tx.clone();
        Arc::new(move |event_type, payload| {
            let _ = tx.send(EngineEvent::external(event_type, payload));
        })
    }
}

pub(crate) struct ActorReceiver {
    rx: mpsc::UnboundedReceiver<ActorCommand>,
    budget_rx: mpsc::UnboundedReceiver<EngineEvent>,
}

pub(crate) fn actor_channel() -> (ActorSender, ActorReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (budget_tx, budget_rx) = mpsc::unbounded_channel();
    (ActorSender { tx, budget_tx }, ActorReceiver { rx, budget_rx })
}

enum TaskCompletion {
    Invoke {
        token: InvokeToken,
        owner_node: NodeId,
        ordinal: usize,
        invoke_id: String,
        result: Result<serde_json::Value, anyhow::Error>,
    },
    Spawn {
        token: InvokeToken,
        id: ChildId,
        result: Result<serde_json::Value, anyhow::Error>,
    },
}

struct InFlightTask {
    cancel: CancellationToken,
    handle: JoinHandle<()>,
    cooperative_cancel: bool,
}

impl InFlightTask {
    fn cancel_and_abort(self) {
        self.cancel.cancel();
        if !self.cooperative_cancel {
            self.handle.abort();
        }
    }
}

/// Cloneable handle to a running Tokio statechart actor backed by [`Engine`].
#[derive(Clone)]
pub struct ActorHandle {
    cmd_tx: mpsc::UnboundedSender<ActorCommand>,
    view_rx: watch::Receiver<ActorView>,
}

impl ActorHandle {
    pub fn spawn(
        graph: Arc<IrGraph>,
        host: ChartEngineHost,
        trace: Arc<TraceHub>,
        initial_snapshot: Option<EngineSnapshot>,
    ) -> Result<Self, ChartRuntimeError> {
        let (sender, receiver) = actor_channel();
        Self::spawn_with_channel(graph, host, trace, initial_snapshot, sender, receiver)
    }

    pub(crate) fn spawn_with_channel(
        graph: Arc<IrGraph>,
        host: ChartEngineHost,
        trace: Arc<TraceHub>,
        initial_snapshot: Option<EngineSnapshot>,
        sender: ActorSender,
        receiver: ActorReceiver,
    ) -> Result<Self, ChartRuntimeError> {
        let clock: Arc<dyn EngineClock> = Arc::new(RealClock::new());
        Self::spawn_with_channel_and_clock(
            graph,
            host,
            trace,
            initial_snapshot,
            clock,
            sender,
            receiver,
        )
    }

    pub(crate) fn spawn_with_channel_and_clock(
        graph: Arc<IrGraph>,
        mut host: ChartEngineHost,
        trace: Arc<TraceHub>,
        initial_snapshot: Option<EngineSnapshot>,
        clock: Arc<dyn EngineClock>,
        sender: ActorSender,
        receiver: ActorReceiver,
    ) -> Result<Self, ChartRuntimeError> {
        let cmd_tx = sender.tx;
        let cmd_rx = receiver.rx;
        host.set_self_mailbox(ActorMailbox {
            cmd_tx: cmd_tx.clone(),
        });
        host.set_clock(Arc::clone(&clock));
        let mut engine = Engine::new(graph, clock);

        let initial_step = match &initial_snapshot {
            Some(snap) => engine.rehydrate(snap, &host),
            None => engine.start(&host),
        };

        let (startup_report, startup_effects) = match initial_step {
            Ok(pair) => pair,
            Err(err) => {
                trace.emit(TraceEvent::Error {
                    message: err.to_string(),
                });
                return Err(err);
            }
        };

        let init_leaves = trace.strip_machine_prefix(engine.active_leaf_full_ids());
        let last_leaves = init_leaves.clone();
        if initial_snapshot.is_none() {
            trace.emit(TraceEvent::Started {
                states: init_leaves,
                actions: trace.label_actions(startup_report.actions.iter().map(String::as_str)),
                context: engine.context().clone(),
                status: engine.status().as_str().to_owned(),
            });
        }

        let budget_rx = receiver.budget_rx;
        let (completion_tx, completion_rx) = mpsc::unbounded_channel();
        let initial_in_flight =
            startup_effects.start_invokes.len() + startup_effects.spawn_children.len();
        let (view_tx, view_rx) = watch::channel(engine.view(initial_in_flight));

        let mut actor_task = ActorTask {
            engine,
            host,
            trace,
            cmd_rx,
            budget_rx,
            completion_tx,
            completion_rx,
            view_tx,
            shutdown: CancellationToken::new(),
            in_flight: HashMap::new(),
            spawned_children: HashMap::new(),
            last_leaves,
        };
        actor_task.apply_effects(startup_effects);
        if actor_task.total_in_flight() != initial_in_flight {
            actor_task.publish_view();
        }

        tokio::spawn(async move {
            actor_task.run().await;
        });

        Ok(Self { cmd_tx, view_rx })
    }

    pub fn mailbox(&self) -> ActorMailbox {
        ActorMailbox {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    pub fn view(&self) -> ActorView {
        self.view_rx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<ActorView> {
        self.view_rx.clone()
    }

    pub async fn send_and_wait(&self, event: EngineEvent) -> Result<(), ChartRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorCommand::Send {
                event,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(ChartRuntimeError::Execution(
                "actor task has stopped".to_owned(),
            ));
        }
        reply_rx
            .await
            .map_err(|_| ChartRuntimeError::Execution("actor task dropped reply".to_owned()))?
    }

    pub async fn snapshot(&self) -> Result<EngineSnapshot, ChartRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorCommand::Snapshot { reply: reply_tx })
            .is_err()
        {
            return Err(ChartRuntimeError::Execution(
                "actor task has stopped".to_owned(),
            ));
        }
        reply_rx
            .await
            .map_err(|_| ChartRuntimeError::Execution("actor task dropped snapshot reply".to_owned()))
    }

    pub async fn fire_due_timers(&self) -> Result<usize, ChartRuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorCommand::FireDueTimers { reply: reply_tx })
            .is_err()
        {
            return Err(ChartRuntimeError::Execution(
                "actor task has stopped".to_owned(),
            ));
        }
        reply_rx
            .await
            .map_err(|_| ChartRuntimeError::Execution("actor task dropped fire_due_timers reply".to_owned()))
    }

    pub async fn wait_done(&self) -> ActorView {
        let mut rx = self.view_rx.clone();
        loop {
            {
                let view = rx.borrow();
                if view.status() != MachineStatus::Running {
                    return view.clone();
                }
            }
            if rx.changed().await.is_err() {
                return rx.borrow().clone();
            }
        }
    }

    pub async fn stop(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorCommand::Stop { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

struct ActorTask {
    engine: Engine,
    host: ChartEngineHost,
    trace: Arc<TraceHub>,
    cmd_rx: mpsc::UnboundedReceiver<ActorCommand>,
    budget_rx: mpsc::UnboundedReceiver<EngineEvent>,
    completion_tx: mpsc::UnboundedSender<TaskCompletion>,
    completion_rx: mpsc::UnboundedReceiver<TaskCompletion>,
    view_tx: watch::Sender<ActorView>,
    shutdown: CancellationToken,
    in_flight: HashMap<InvokeToken, (String, InFlightTask)>,
    spawned_children: HashMap<ChildId, (InvokeToken, InFlightTask)>,
    last_leaves: Vec<String>,
}

impl ActorTask {
    fn total_in_flight(&self) -> usize {
        self.in_flight.len() + self.spawned_children.len()
    }

    fn drain_budget_events(&mut self) {
        while let Ok(ev) = self.budget_rx.try_recv() {
            let _ = self.process_event(&ev);
            if self.engine.status() != MachineStatus::Running {
                break;
            }
        }
    }

    async fn run(mut self) {
        loop {
            self.drain_budget_events();

            let next_sleep = if self.engine.clock().is_simulated() {
                None
            } else {
                self.engine.next_timer_due_ms().map(|due_ms| {
                    let now = self.engine.clock().now_ms();
                    let wait_ms = (due_ms - now).max(0.0);
                    let dur = Duration::try_from_secs_f64(wait_ms / 1000.0).unwrap_or(Duration::MAX);
                    tokio::time::sleep(dur)
                })
            };

            tokio::select! {
                biased;
                Some(ev) = self.budget_rx.recv() => {
                    let _ = self.process_event(&ev);
                }
                maybe_cmd = self.cmd_rx.recv() => {
                    self.drain_budget_events();
                    match maybe_cmd {
                        Some(ActorCommand::Send { event, reply }) => {
                            let res = self.process_event(&event);
                            let _ = reply.send(res);
                        }
                        Some(ActorCommand::Dispatch { event }) => {
                            let _ = self.process_event(&event);
                        }
                        Some(ActorCommand::Snapshot { reply }) => {
                            let _ = reply.send(self.engine.snapshot());
                        }
                        Some(ActorCommand::FireDueTimers { reply }) => {
                            let now = self.engine.clock().now_ms();
                            let wall_now = self.engine.clock().wall_epoch_ms();
                            let mut fired = 0_usize;
                            while self.engine.status() == MachineStatus::Running {
                                let Some(ev) = self.engine.pop_due_timer_at(now, wall_now) else {
                                    break;
                                };
                                fired += 1;
                                let _ = self.process_event(&ev);
                            }
                            let _ = reply.send(fired);
                        }
                        Some(ActorCommand::Stop { reply }) => {
                            self.shutdown.cancel();
                            let cancel = self.engine.stop();
                            self.apply_effects(cancel);
                            self.trace.emit(TraceEvent::Stopped {
                                states: self.trace.strip_machine_prefix(self.engine.active_leaf_full_ids()),
                                status: self.engine.status().as_str().to_owned(),
                            });
                            self.publish_view();
                            let _ = reply.send(());
                            return;
                        }
                        None => {
                            self.shutdown.cancel();
                            let cancel = self.engine.stop();
                            self.apply_effects(cancel);
                            self.publish_view();
                            return;
                        }
                    }
                }
                Some(comp) = self.completion_rx.recv() => {
                    self.drain_budget_events();
                    self.handle_completion(comp);
                }
                _ = async {
                    match next_sleep {
                        Some(s) => s.await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.drain_budget_events();
                    let now = self.engine.clock().now_ms();
                    let wall_now = self.engine.clock().wall_epoch_ms();
                    while let Some(ev) = self.engine.pop_due_timer_at(now, wall_now) {
                        let _ = self.process_event(&ev);
                        if self.engine.status() != MachineStatus::Running {
                            break;
                        }
                    }
                }
            }
        }
    }

    fn handle_completion(&mut self, comp: TaskCompletion) {
        match comp {
            TaskCompletion::Invoke {
                token,
                owner_node,
                ordinal,
                invoke_id,
                result,
            } => {
                let Some((inv_id, _)) = self.in_flight.remove(&token) else {
                    return;
                };
                if let Ok(mut map) = self.host.child_mailboxes().lock() {
                    map.remove(&inv_id);
                }
                if !self.engine.complete_invoke_token(owner_node, token) {
                    self.publish_view();
                    return;
                }
                match result {
                    Ok(output) => {
                        let ev = EngineEvent::done_actor(owner_node, ordinal, &invoke_id, output);
                        let _ = self.process_event(&ev);
                    }
                    Err(err) => {
                        if let Some(abort_msg) = extract_fatal_abort(&err) {
                            let cancel = self.engine.abort(abort_msg.clone());
                            self.apply_effects(cancel);
                            self.trace.emit(TraceEvent::Error { message: abort_msg });
                            self.publish_view();
                        } else {
                            let ev = EngineEvent::error_actor(
                                owner_node,
                                ordinal,
                                &invoke_id,
                                format!("{err:#}"),
                            );
                            let _ = self.process_event(&ev);
                        }
                    }
                }
            }
            TaskCompletion::Spawn { token, id, result } => {
                let is_current = self
                    .spawned_children
                    .get(&id)
                    .is_some_and(|(tok, _)| *tok == token);
                if !is_current {
                    return;
                }
                self.spawned_children.remove(&id);
                if let Ok(mut map) = self.host.child_mailboxes().lock() {
                    map.remove(id.as_str());
                }
                if !self.engine.complete_spawned_child(&id, token) {
                    self.publish_view();
                    return;
                }
                match result {
                    Ok(output) => {
                        let mut payload = serde_json::Map::new();
                        payload.insert("output".to_owned(), output);
                        let ev = EngineEvent::internal(
                            format!("starness.done.actor.{id}"),
                            serde_json::Value::Object(payload),
                        );
                        let _ = self.process_event(&ev);
                    }
                    Err(err) => {
                        if let Some(abort_msg) = extract_fatal_abort(&err) {
                            let cancel = self.engine.abort(abort_msg.clone());
                            self.apply_effects(cancel);
                            self.trace.emit(TraceEvent::Error { message: abort_msg });
                            self.publish_view();
                        } else {
                            let mut payload = serde_json::Map::new();
                            payload.insert(
                                "error".to_owned(),
                                serde_json::Value::String(format!("{err:#}")),
                            );
                            let ev = EngineEvent::internal(
                                format!("starness.error.actor.{id}"),
                                serde_json::Value::Object(payload),
                            );
                            let _ = self.process_event(&ev);
                        }
                    }
                }
            }
        }
    }

    fn process_event(&mut self, event: &EngineEvent) -> Result<(), ChartRuntimeError> {
        if self.engine.status() != MachineStatus::Running {
            self.trace.emit(TraceEvent::EventDropped {
                event_type: event.event_type().to_owned(),
                reason: "machine_not_running".to_owned(),
            });
            return Ok(());
        }
        match self.engine.step(event, &self.host) {
            Ok((report, effects)) => {
                self.apply_effects(effects);
                if let EngineEvent::External {
                    event_type,
                    payload,
                } = event
                    && self.engine.status() == MachineStatus::Running
                {
                    let targets: Vec<ActorMailbox> = self
                        .host
                        .child_mailboxes()
                        .lock()
                        .map(|map| {
                            map.values()
                                .filter(|entry| entry.auto_forward)
                                .map(|entry| entry.mailbox.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    for child in targets {
                        child.send(EngineEvent::external(event_type.clone(), payload.clone()));
                    }
                }
                self.emit_transition(event, &report);
                self.publish_view();
                Ok(())
            }
            Err(err) => {
                let msg = err.to_string();
                let cancel = self.engine.fail(msg.clone());
                self.apply_effects(cancel);
                self.trace.emit(TraceEvent::Error { message: msg });
                self.publish_view();
                Err(err)
            }
        }
    }

    fn emit_transition(&mut self, event: &EngineEvent, report: &StepReport) {
        let to = self
            .trace
            .strip_machine_prefix(self.engine.active_leaf_full_ids());
        let from = std::mem::replace(&mut self.last_leaves, to.clone());
        self.trace.emit(TraceEvent::Transition {
            event: TraceEventInfo {
                event_type: event.event_type().to_owned(),
                payload: event.payload().into_owned(),
                origin: origin_to_value(event.origin()),
            },
            from,
            to,
            actions: self
                .trace
                .label_actions(report.actions.iter().map(String::as_str)),
            changed: report.changed,
            unhandled: report.unhandled,
            context: self.engine.context().clone(),
            status: self.engine.status().as_str().to_owned(),
            output: self.engine.output().clone(),
            error: self.engine.error().map(str::to_owned),
        });
    }

    fn apply_effects(&mut self, effects: StepEffects) {
        for tok in effects.cancel_invokes {
            if let Some((inv_id, task)) = self.in_flight.remove(&tok) {
                if let Ok(mut map) = self.host.child_mailboxes().lock() {
                    map.remove(&inv_id);
                }
                task.cancel_and_abort();
            }
        }
        for child_id in effects.stop_children {
            if let Some((_, task)) = self.spawned_children.remove(&child_id) {
                task.cancel_and_abort();
            }
            if let Ok(mut map) = self.host.child_mailboxes().lock() {
                map.remove(child_id.as_str());
            }
        }
        for spec in effects.start_invokes {
            self.spawn_invoke(spec);
        }
        for spec in effects.spawn_children {
            self.spawn_dynamic_child(spec);
        }
    }

    fn spawn_invoke(&mut self, spec: InvokeSpec) {
        let host = self.host.clone();
        let completion_tx = self.completion_tx.clone();
        let token = spec.token;
        let owner_node = spec.owner_node;
        let ordinal = spec.ordinal;
        let invoke_id = spec.invoke_id.clone();
        let inv_id_for_map = invoke_id.clone();
        let cancel = self.shutdown.child_token();
        let cancel_task = cancel.clone();
        let cooperative_cancel = matches!(
            spec.effect.builtin_service(),
            Some(starness_ir::BuiltinService::Statechart)
        );
        let handle = tokio::spawn(async move {
            let result = if cooperative_cancel {
                let res = host.run_async_invoke(spec, cancel_task.clone()).await;
                if cancel_task.is_cancelled() {
                    return;
                }
                res
            } else {
                tokio::select! {
                    biased;
                    () = cancel_task.cancelled() => return,
                    res = host.run_async_invoke(spec, cancel_task.clone()) => res,
                }
            };
            let _ = completion_tx.send(TaskCompletion::Invoke {
                token,
                owner_node,
                ordinal,
                invoke_id,
                result,
            });
        });
        self.in_flight.insert(
            token,
            (
                inv_id_for_map,
                InFlightTask {
                    cancel,
                    handle,
                    cooperative_cancel,
                },
            ),
        );
    }

    fn spawn_dynamic_child(&mut self, spec: SpawnSpec) {
        let host = self.host.clone();
        let completion_tx = self.completion_tx.clone();
        let token = spec.token;
        let id = spec.id.clone();
        let id_for_map = id.clone();
        let service_name = spec.src.as_service_name().to_owned();
        let effect = EffectSpec::from_service_and_expr(spec.src, spec.input);
        let invoke_spec = InvokeSpec {
            token,
            owner_node: NodeId(0),
            ordinal: 0,
            invoke_id: id.as_str().to_owned(),
            state_key: format!("__spawn:{id}"),
            service_name,
            effect,
            auto_forward: spec.auto_forward,
            branch_name: None,
            context_snapshot: spec.context_snapshot,
        };
        let cancel = self.shutdown.child_token();
        let cancel_task = cancel.clone();
        let cooperative_cancel = matches!(
            invoke_spec.effect.builtin_service(),
            Some(starness_ir::BuiltinService::Statechart)
        );
        let handle = tokio::spawn(async move {
            let result = if cooperative_cancel {
                let res = host.run_async_invoke(invoke_spec, cancel_task.clone()).await;
                if cancel_task.is_cancelled() {
                    return;
                }
                res
            } else {
                tokio::select! {
                    biased;
                    () = cancel_task.cancelled() => return,
                    res = host.run_async_invoke(invoke_spec, cancel_task.clone()) => res,
                }
            };
            let _ = completion_tx.send(TaskCompletion::Spawn { token, id, result });
        });
        self.spawned_children.insert(
            id_for_map,
            (
                token,
                InFlightTask {
                    cancel,
                    handle,
                    cooperative_cancel,
                },
            ),
        );
    }

    fn publish_view(&self) {
        let _ = self.view_tx.send(self.engine.view(self.total_in_flight()));
    }
}
