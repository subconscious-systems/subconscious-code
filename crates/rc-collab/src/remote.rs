//! `RemoteRuntime` — a [`rc_rt::RuntimeApi`] backed by a network connection to
//! a host. The normal TUI drives it exactly as it would a local `Runtime`; it
//! runs no agent and persists nothing.

use std::time::Duration;

use rc_rt::{AgentEvent, EventStream, PeerStatus, RuntimeApi, UserAction};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

/// Commands the runtime sends to its connection task.
pub(crate) enum ClientOut {
    Action(UserAction),
    Bye,
}

pub struct RemoteRuntime {
    events: broadcast::Sender<AgentEvent>,
    out: mpsc::UnboundedSender<ClientOut>,
    task: Option<JoinHandle<()>>,
    host: String,
}

impl RemoteRuntime {
    pub(crate) fn new(
        events: broadcast::Sender<AgentEvent>,
        out: mpsc::UnboundedSender<ClientOut>,
        task: JoinHandle<()>,
        host: String,
    ) -> Self {
        Self {
            events,
            out,
            task: Some(task),
            host,
        }
    }
}

impl RuntimeApi for RemoteRuntime {
    fn subscribe(&self) -> EventStream {
        // Subscribe first, then announce presence, so the new subscriber sees
        // its own initial status (broadcast delivers only to live receivers).
        let rx = self.events.subscribe();
        let _ = self.events.send(AgentEvent::Peer(PeerStatus {
            role: "client".to_string(),
            connected: true,
            detail: self.host.clone(),
        }));
        EventStream::from_broadcast(rx)
    }

    fn try_action(&self, action: UserAction) -> bool {
        self.out.send(ClientOut::Action(action)).is_ok()
    }

    fn action(&self, action: UserAction) {
        let _ = self.out.send(ClientOut::Action(action));
    }

    fn shutdown_blocking(&mut self, _timeout: Duration) {
        let _ = self.out.send(ClientOut::Bye);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}
