//! The collaborative-session wire protocol: length-delimited JSON frames over
//! TCP (see [`crate::codec`]). Internally tagged with `type`, matching the
//! repo's `Turn` / `ToolResultBody` idiom.

use rc_core::{AgentMode, Turn};
use rc_rt::{AgentEvent, UserAction};
use serde::{Deserialize, Serialize};

use crate::lease::Term;

/// Bumped when the frame set changes incompatibly; a mismatch is refused at
/// handshake rather than mis-parsed.
pub const COLLAB_PROTOCOL_VERSION: u16 = 1;

/// Largest single frame we will read, to bound a hostile peer's allocation.
pub const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;

/// Stable node identity — a Tailscale hostname or a configured id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeId(pub String);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerFrame {
    /// First frame from a client: authenticate and identify.
    Hello {
        protocol: u16,
        token: String,
        node: NodeId,
    },
    /// Host's reply to an accepted `Hello`: declares the session and seeds the
    /// client's transcript/display facts.
    Welcome {
        protocol: u16,
        host: NodeId,
        session_id: String,
        history: Vec<Turn>,
        initial_mode: AgentMode,
        model_name: String,
        cwd: String,
    },
    /// A live agent event, host → client.
    Event {
        seq: u64,
        event: AgentEvent,
    },
    /// A user action, client → host.
    Action {
        action: UserAction,
    },
    /// Liveness probe; the peer answers `Pong`.
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    /// The sender is closing the session.
    Bye {
        reason: String,
    },
    /// Handshake/protocol failure; the peer should close.
    Error {
        reason: String,
    },
    /// Leader liveness plus its term. Sent periodically by the leader.
    Heartbeat {
        term: Term,
        leader: NodeId,
    },
    /// A node claims leadership at `term` (won an election, or was granted it
    /// by a yielding leader). Receivers adopt the higher term and become
    /// followers, so a stale returning leader steps down.
    Promote {
        term: Term,
        leader: NodeId,
    },
    /// The preferred (original host) node asks the current non-preferred leader
    /// to yield so it can reclaim leadership on return.
    Reclaim {
        node: NodeId,
    },
    /// A replica asks for the session-log tail from `from` onward.
    RequestTail {
        from: usize,
    },
    /// The session-log turns from `from` onward, for reconciliation.
    ReplicateTurns {
        from: usize,
        turns: Vec<Turn>,
    },
}
