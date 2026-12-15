//! `RuntimeApi` — the seam a UI targets so it can run against either an
//! in-process [`Runtime`] or a remote client (e.g. `rc-collab`'s
//! `RemoteRuntime`). The TUI holds a `Box<dyn RuntimeApi>` and never learns
//! whether the agent is local or across the network.

use std::time::Duration;

use crate::action::UserAction;
use crate::runtime::{EventStream, Runtime};

pub trait RuntimeApi: Send {
    /// A fresh, independent view of the agent event stream. May be called any
    /// number of times.
    fn subscribe(&self) -> EventStream;

    /// Try to push a user action, returning whether it was accepted.
    fn try_action(&self, action: UserAction) -> bool;

    /// Push a user action, ignoring acceptance (the common fire-and-forget).
    fn action(&self, action: UserAction);

    /// Graceful shutdown for a synchronous host (the TUI runs on a blocking
    /// thread and cannot await the async joins).
    fn shutdown_blocking(&mut self, timeout: Duration);
}

impl RuntimeApi for Runtime {
    fn subscribe(&self) -> EventStream {
        Runtime::subscribe(self)
    }

    fn try_action(&self, action: UserAction) -> bool {
        Runtime::try_action(self, action)
    }

    fn action(&self, action: UserAction) {
        Runtime::action(self, action)
    }

    fn shutdown_blocking(&mut self, timeout: Duration) {
        Runtime::shutdown_blocking(self, timeout)
    }
}
