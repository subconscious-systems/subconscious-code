//! `Runtime` — the handle a host (TUI or test) holds. Spawns the driver and pump
//! tasks on the current tokio runtime and exposes a bounded, coalescing event
//! handle plus a bounded sync `action` sender.
//!
//! Must be constructed inside a tokio runtime context — it `tokio::spawn`s the
//! driver and pump. A non-async caller panics at `spawn`.

use rc_core::{AgentLoop, EventSink, Session};
use rc_session::SessionStore;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::action::UserAction;
use crate::driver::{driver_task, DriverCmd, DriverTask};
use crate::event::{self, AgentEvent, EventSender};
use crate::prompter::{PendingAsks, RuntimePrompter};
use crate::pump::pump_task;
use crate::sink::{RuntimeSink, SessionWriter};

/// Fan-out capacity after the coalescing queue. The producer-side queue already
/// bounds how much is buffered and coalesces deltas, so this is generous slack
/// for slow viewers; a viewer that falls further behind gets `Lagged` and can
/// resync from history.
const EVENT_BROADCAST_CAP: usize = 1_024;

pub struct Runtime {
    /// Fan-out to every subscriber (local TUI + each remote viewer).
    events_bcast: broadcast::Sender<AgentEvent>,
    /// Producer-side bounded/coalescing queue; kept for `control()` notices.
    events_tx: EventSender,
    actions_tx: mpsc::Sender<UserAction>,
    driver: Option<JoinHandle<()>>,
    pump: Option<JoinHandle<()>>,
    /// Drains the producer queue and republishes to `events_bcast`.
    republisher: Option<JoinHandle<()>>,
}

/// Cloneable control plane for host watchdogs. It deliberately exposes no
/// session or task ownership; a resource monitor can report pressure and ask
/// for graceful cancellation without being able to bypass runtime ordering.
#[derive(Clone)]
pub struct RuntimeControl {
    actions: mpsc::Sender<UserAction>,
    events: EventSender,
    events_bcast: broadcast::Sender<AgentEvent>,
}

impl RuntimeControl {
    pub fn action(&self, action: UserAction) {
        let _ = self.actions.try_send(action);
    }

    pub fn notice(&self, message: impl Into<String>) {
        self.events.send(AgentEvent::Notice(message.into()));
    }

    /// Inject an event onto the runtime's stream (fanned out to every
    /// subscriber). Used by the collab layer to publish `Peer` status.
    pub fn emit(&self, event: AgentEvent) {
        self.events.send(event);
    }

    /// A fresh subscription for a new viewer (e.g. one remote client).
    pub fn subscribe(&self) -> EventStream {
        EventStream::from_broadcast(self.events_bcast.subscribe())
    }
}

impl Runtime {
    /// Build the runtime and spawn its driver + pump on the current tokio
    /// runtime. Panics outside a runtime context.
    ///
    /// `store` is an optional session-persistence handle; when `Some`, the
    /// driver appends each completed turn to it (crash recovery, §9). `None`
    /// for headless/ephemeral runs.
    pub fn new(
        agent: std::sync::Arc<AgentLoop>,
        session: Session,
        store: Option<SessionStore>,
    ) -> Self {
        // There is exactly one producer-side consumer: the republisher task
        // below. Streaming deltas are coalesced into the bounded queue; terminal
        // turn events are retained preferentially when a stalled producer forces
        // compaction. The republisher then fans each event out to every
        // subscriber over a broadcast channel, so the local TUI and any number
        // of remote viewers each observe the same ordered stream.
        let (events_tx, mut events_rx) = event::channel();
        let (events_bcast, _) = broadcast::channel::<AgentEvent>(EVENT_BROADCAST_CAP);
        let bcast_tx = events_bcast.clone();
        let republisher = tokio::spawn(async move {
            while let Some(event) = events_rx.recv().await {
                // `send` errors only when there are no live subscribers; the
                // queue's own coalescing already handled backpressure.
                let _ = bcast_tx.send(event);
            }
        });
        let (actions_tx, actions_rx) = mpsc::channel::<UserAction>(64);
        let (driver_tx, driver_rx) = mpsc::channel::<DriverCmd>(16);
        let (feedback_tx, feedback_rx) = mpsc::channel(4);

        let pending = std::sync::Arc::new(PendingAsks::new());
        let store = store.map(|store| SessionWriter::new(events_tx.clone(), store));
        let sink = std::sync::Arc::new(RuntimeSink::new(events_tx.clone(), store.clone()))
            as std::sync::Arc<dyn EventSink>;
        let prompter = RuntimePrompter::new(events_tx.clone(), pending.clone());
        let permission = agent.permission.clone();

        let driver = tokio::spawn(driver_task(
            DriverTask {
                agent,
                session,
                sink,
                prompter,
                events: events_tx.clone(),
                store,
                feedback: feedback_tx,
            },
            driver_rx,
        ));
        let pump = tokio::spawn(pump_task(
            actions_rx,
            driver_tx,
            events_tx.clone(),
            permission,
            pending,
            feedback_rx,
        ));

        Self {
            events_bcast,
            events_tx,
            actions_tx,
            driver: Some(driver),
            pump: Some(pump),
            republisher: Some(republisher),
        }
    }

    /// Subscribe to the agent event stream. May be called any number of times —
    /// each call yields an independent view of the same ordered stream (the
    /// local TUI is one; each remote viewer is another). Drain with sync
    /// [`EventStream::try_next`] (TUI) or async [`EventStream::recv`] (tests).
    pub fn subscribe(&self) -> EventStream {
        EventStream {
            rx: self.events_bcast.subscribe(),
        }
    }

    pub fn control(&self) -> RuntimeControl {
        RuntimeControl {
            actions: self.actions_tx.clone(),
            events: self.events_tx.clone(),
            events_bcast: self.events_bcast.clone(),
        }
    }

    /// Push a user action (sync — safe from any thread/task).
    pub fn action(&self, action: UserAction) {
        self.try_action(action);
    }

    /// Try to push a user action, returning whether the runtime accepted it.
    /// Interactive hosts use this when they must only mutate local UI state
    /// after the matching action is safely in the runtime queue.
    pub fn try_action(&self, action: UserAction) -> bool {
        if self.actions_tx.try_send(action).is_err() {
            self.events_tx.send(AgentEvent::Notice(
                "runtime action queue is full; input was not accepted".into(),
            ));
            false
        } else {
            true
        }
    }

    /// Stop the runtime: dropping `actions_tx` makes the pump exit, which drops
    /// `driver_tx`, which makes the driver exit once its current turn finishes.
    pub async fn shutdown(mut self) {
        let _ = self.actions_tx.send(UserAction::Quit).await;
        self.join_until(Duration::from_secs(5)).await;
    }

    /// Graceful shutdown for the synchronous terminal host. The TUI itself
    /// runs on a blocking thread, so it cannot await Tokio joins directly. It
    /// still gives cancellation, driver cleanup, session flushes, and child
    /// reaping a bounded grace period before aborting a wedged task.
    pub fn shutdown_blocking(&mut self, timeout: Duration) {
        let _ = self.actions_tx.blocking_send(UserAction::Quit);
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline
            && self
                .pump
                .iter()
                .chain(self.driver.iter())
                .any(|task| !task.is_finished())
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        finish_or_abort(&mut self.pump);
        finish_or_abort(&mut self.driver);
    }

    async fn join_until(&mut self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        join_task_until(&mut self.pump, deadline).await;
        join_task_until(&mut self.driver, deadline).await;
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.actions_tx.try_send(UserAction::Quit);
        // Explicit shutdown is the normal path. Drop is only an emergency
        // fallback, where aborting is preferable to silently detaching tasks
        // that retain a session and its background processes indefinitely.
        if let Some(task) = self.pump.take() {
            task.abort();
        }
        if let Some(task) = self.driver.take() {
            task.abort();
        }
        if let Some(task) = self.republisher.take() {
            task.abort();
        }
    }
}

async fn join_task_until(task: &mut Option<JoinHandle<()>>, deadline: tokio::time::Instant) {
    let Some(mut handle) = task.take() else {
        return;
    };
    match tokio::time::timeout_at(deadline, &mut handle).await {
        Ok(_) => {}
        Err(_) => {
            handle.abort();
            let _ = handle.await;
        }
    }
}

fn finish_or_abort(task: &mut Option<JoinHandle<()>>) {
    if let Some(handle) = task.take() {
        if !handle.is_finished() {
            handle.abort();
        }
    }
}

/// A handle onto the agent event stream, backed by a broadcast subscriber.
/// Hosts that don't run a tokio runtime (the TUI) drain it synchronously via
/// [`EventStream::try_next`]; async hosts (tests) use [`EventStream::recv`].
pub struct EventStream {
    rx: broadcast::Receiver<AgentEvent>,
}

impl EventStream {
    /// Wrap a broadcast subscriber directly. Used by remote runtimes (e.g.
    /// `rc-collab`) that own their own fan-out rather than a local `Runtime`.
    pub fn from_broadcast(rx: broadcast::Receiver<AgentEvent>) -> Self {
        Self { rx }
    }

    /// Non-blocking receive: the next event, or `None` when empty/closed. The
    /// `Result` wrapper reports a lagging viewer as `Err(missed)`: the broadcast
    /// dropped `missed` events for this subscriber because it was too slow.
    pub fn try_next(&mut self) -> Option<Result<AgentEvent, u64>> {
        match self.rx.try_recv() {
            Ok(event) => Some(Ok(event)),
            Err(broadcast::error::TryRecvError::Lagged(missed)) => Some(Err(missed)),
            Err(broadcast::error::TryRecvError::Empty) => None,
            Err(broadcast::error::TryRecvError::Closed) => None,
        }
    }

    /// Blocking async receive (for hosts running a tokio runtime).
    pub async fn recv(&mut self) -> Option<Result<AgentEvent, u64>> {
        match self.rx.recv().await {
            Ok(event) => Some(Ok(event)),
            Err(broadcast::error::RecvError::Lagged(missed)) => Some(Err(missed)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}
