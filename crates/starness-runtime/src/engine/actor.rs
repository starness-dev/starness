use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use super::clock::{EngineClock, RealClock};
use super::host::{ChartEngineHost, origin_to_value};
use super::step::{Engine, extract_fatal_abort};
use super::types::{
    ActorView, EngineEvent, EngineSnapshot, InvokeSpec, InvokeToken, IrGraph, MachineStatus,
    NodeId, StepEffects, StepReport,
};
use crate::ChartRuntimeError;
use crate::trace::{TraceEvent, TraceEventInfo, TraceHub};

enum ActorCommand {
    Send {
        event: EngineEvent,
        reply: oneshot::Sender<Result<(), ChartRuntimeError>>,
    },
    Snapshot {
        reply: oneshot::Sender<EngineSnapshot>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
}

struct InvokeCompletion {
    token: InvokeToken,
    owner_node: NodeId,
    ordinal: usize,
    invoke_id: String,
    result: Result<serde_json::Value, anyhow::Error>,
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
        let clock: Arc<dyn EngineClock> = Arc::new(RealClock::new());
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

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let initial_in_flight = startup_effects.start_invokes.len();
        let (view_tx, view_rx) = watch::channel(engine.view(initial_in_flight));

        let mut actor_task = ActorTask {
            engine,
            host,
            trace,
            cmd_rx,
            done_tx,
            done_rx,
            view_tx,
            in_flight: HashMap::new(),
            last_leaves,
        };
        actor_task.apply_effects(startup_effects);
        if actor_task.in_flight.len() != initial_in_flight {
            actor_task.publish_view();
        }

        tokio::spawn(async move {
            actor_task.run().await;
        });

        Ok(Self { cmd_tx, view_rx })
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

    pub async fn wait_done(&self) -> ActorView {
        let mut rx = self.view_rx.clone();
        loop {
            {
                let view = rx.borrow();
                if view.status != MachineStatus::Running {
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
    done_tx: mpsc::UnboundedSender<InvokeCompletion>,
    done_rx: mpsc::UnboundedReceiver<InvokeCompletion>,
    view_tx: watch::Sender<ActorView>,
    in_flight: HashMap<InvokeToken, JoinHandle<()>>,
    last_leaves: Vec<String>,
}

impl ActorTask {
    async fn run(mut self) {
        loop {
            let next_sleep = self.engine.next_timer_due_ms().map(|due_ms| {
                let now = self.engine.clock().now_ms();
                let wait_ms = (due_ms - now).max(0.0);
                tokio::time::sleep(Duration::from_secs_f64(wait_ms / 1000.0))
            });

            tokio::select! {
                maybe_cmd = self.cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(ActorCommand::Send { event, reply }) => {
                            let res = self.process_event(&event);
                            let _ = reply.send(res);
                        }
                        Some(ActorCommand::Snapshot { reply }) => {
                            let _ = reply.send(self.engine.snapshot());
                        }
                        Some(ActorCommand::Stop { reply }) => {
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
                            let cancel = self.engine.stop();
                            self.apply_effects(cancel);
                            self.publish_view();
                            return;
                        }
                    }
                }
                Some(comp) = self.done_rx.recv() => {
                    if self.in_flight.remove(&comp.token).is_none() {
                        continue;
                    }
                    if !self.engine.complete_invoke_token(comp.owner_node, comp.token) {
                        self.publish_view();
                        continue;
                    }
                    match comp.result {
                        Ok(output) => {
                            let ev = EngineEvent::done_actor(
                                comp.owner_node,
                                comp.ordinal,
                                &comp.invoke_id,
                                output,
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
                                let ev = EngineEvent::error_actor(
                                    comp.owner_node,
                                    comp.ordinal,
                                    &comp.invoke_id,
                                    format!("{err:#}"),
                                );
                                let _ = self.process_event(&ev);
                            }
                        }
                    }
                }
                _ = async {
                    match next_sleep {
                        Some(s) => s.await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let now = self.engine.clock().now_ms();
                    while let Some(ev) = self.engine.pop_due_timer(now) {
                        let _ = self.process_event(&ev);
                        if self.engine.status() != MachineStatus::Running {
                            break;
                        }
                    }
                }
            }
        }
    }

    fn process_event(&mut self, event: &EngineEvent) -> Result<(), ChartRuntimeError> {
        if self.engine.status() != MachineStatus::Running {
            self.trace.emit(TraceEvent::EventDropped {
                event_type: event.event_type.clone(),
                reason: "machine_not_running".to_owned(),
            });
            return Ok(());
        }
        match self.engine.step(event, &self.host) {
            Ok((report, effects)) => {
                self.apply_effects(effects);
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
                event_type: event.event_type.clone(),
                payload: event.payload.clone(),
                origin: origin_to_value(event.origin),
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
            if let Some(handle) = self.in_flight.remove(&tok) {
                handle.abort();
            }
        }
        for spec in effects.start_invokes {
            self.spawn_invoke(spec);
        }
    }

    fn spawn_invoke(&mut self, spec: InvokeSpec) {
        let host = self.host.clone();
        let done_tx = self.done_tx.clone();
        let token = spec.token;
        let owner_node = spec.owner_node;
        let ordinal = spec.ordinal;
        let invoke_id = spec.invoke_id.clone();
        let handle = tokio::spawn(async move {
            let result = host.run_async_invoke(spec).await;
            let _ = done_tx.send(InvokeCompletion {
                token,
                owner_node,
                ordinal,
                invoke_id,
                result,
            });
        });
        self.in_flight.insert(token, handle);
    }

    fn publish_view(&self) {
        let _ = self.view_tx.send(self.engine.view(self.in_flight.len()));
    }
}
