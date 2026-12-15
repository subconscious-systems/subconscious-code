//! Local configuration for a collaborative session, resolved by the CLI from
//! settings/env.

use std::net::ToSocketAddrs;
use std::path::PathBuf;

use rc_core::AgentMode;

/// Resolved collaboration settings for one side of a session.
#[derive(Clone, Debug)]
pub struct CollabConfig {
    /// `host:port` to bind (host) — e.g. `0.0.0.0:8790` or a tailnet address.
    pub bind: String,
    /// Shared secret. Empty means "loopback only".
    pub token: String,
    /// This node's identity (tailnet hostname or configured id).
    pub node: String,
}

impl CollabConfig {
    /// True when every address the bind string resolves to is loopback.
    /// Unresolvable hostnames are treated as non-loopback (fail closed).
    fn is_loopback_bind(&self) -> bool {
        self.bind
            .to_socket_addrs()
            .map(|mut addrs| addrs.all(|addr| addr.ip().is_loopback()))
            .unwrap_or(false)
    }

    /// Refuse to expose a peer-control port on a non-loopback address without a
    /// token (mirrors the DLR sidecar guard).
    pub fn ensure_bindable(&self) -> anyhow::Result<()> {
        if self.token.is_empty() && !self.is_loopback_bind() {
            anyhow::bail!(
                "refusing to expose a collaborative session without a token; \
                 set SC_COLLAB_TOKEN (or the configured token env) or bind to loopback"
            );
        }
        Ok(())
    }
}

/// Session facts the host sends in `Welcome` so a joining client can render
/// identically and reconstruct a `Session` if it ever has to (Phase B).
#[derive(Clone, Debug)]
pub struct SessionMeta {
    pub session_id: String,
    pub model: String,
    pub initial_mode: AgentMode,
    pub cwd: String,
    /// This host's node id.
    pub node: String,
    /// Path to the host's session JSONL, read fresh on each join to seed the
    /// client's transcript. `None` for an ephemeral (unpersisted) session.
    pub session_path: Option<PathBuf>,
}
