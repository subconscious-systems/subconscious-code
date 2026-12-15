//! rc-collab: share one live `marathon` session between two machines on a
//! Tailscale network.
//!
//! Phase A scope is **view + prompt**: one node (the *host*) owns the agent,
//! the session file, the workspace, and the model credential; the other (the
//! *client*) streams the live session and can submit prompts, but runs no agent
//! and writes nothing to its own disk. Working-tree file sync and dual-edit
//! failover are deliberately out of scope here.
//!
//! Layout:
//! - [`protocol`] — the length-delimited JSON frame set.
//! - [`server`] — the host side: accept clients, forward events, inject actions.
//! - [`client`] — the joining side: connect, handshake, then drive a
//!   [`RemoteRuntime`] that the normal TUI renders.
//! - [`RemoteRuntime`] implements [`rc_rt::RuntimeApi`], so the TUI is unaware
//!   whether the agent is local or remote.
//! - [`lease`] — the leader-lease state machine that lets one of two replicas
//!   drive at a time and hand over on failover.
//! - [`replica`] — append-only log reconciliation (fingerprint + suffix sync).
//!
//! Failover (lets the second machine keep going while the first is offline, and
//! reconcile on return) is built on `lease` + `replica`; the working tree the
//! agent edits is still not replicated.

mod client;
mod codec;
mod config;
pub mod coordinator;
pub mod lease;
mod node;
mod protocol;
mod remote;
pub mod replica;
mod server;

pub use client::{connect, normalize_addr, ClientSession, DEFAULT_COLLAB_PORT};
pub use config::{CollabConfig, SessionMeta};
pub use coordinator::{Coordinator, Log};
pub use lease::{Lease, Role, Term, Transition, DEFAULT_HEARTBEAT, DEFAULT_LEASE_TTL};
pub use node::{announce_role, drive, DriveExit, PeerLink, TcpLink};
pub use protocol::{NodeId, PeerFrame, COLLAB_PROTOCOL_VERSION, MAX_FRAME_BYTES};
pub use remote::RemoteRuntime;
pub use replica::{compare, fingerprint, suffix, LogFingerprint, Reconcile};
pub use server::{serve, CollabServer};
