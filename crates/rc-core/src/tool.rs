//! The `Tool` trait, concurrency classes, outcomes, and per-call context (§6).

use crate::state::{SharedChangeJournal, SharedReadRegistry, SharedShellState};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// How a tool may run relative to others in the same batch (§4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Concurrency {
    /// Pure reads — run concurrently, bounded by a semaphore (default 8).
    Parallel,
    /// FS mutations — serialize among themselves, in model order.
    SerialWrite,
    /// Run alone; drain everything else first.
    Exclusive,
}

/// A tool's outcome. Rendered to the `role:tool` message content by the loop.
#[derive(Debug, Clone)]
pub enum ToolOutcome {
    Ok {
        content: String,
        truncated: bool,
        /// Host-only side effects such as exact file-change snapshots. These
        /// reach the TUI event stream but are omitted from model context.
        artifacts: Vec<Artifact>,
    },
    Denied {
        reason: String,
    },
    Error {
        message: String,
        retryable: bool,
    },
    Interrupted,
}

impl ToolOutcome {
    pub fn ok(content: String) -> Self {
        Self::Ok {
            content,
            truncated: false,
            artifacts: Vec::new(),
        }
    }
    pub fn error(message: String) -> Self {
        Self::Error {
            message,
            retryable: false,
        }
    }
}

/// A host-visible side effect produced by a successful tool call. Artifacts are
/// deliberately separate from the model-facing result text: the TUI can render
/// a full diff without paying to resend that diff to the model on every later
/// request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Artifact {
    /// The exact before/after bytes of a text-file mutation. `None` means the
    /// file did not exist on that side (create/delete). `Write` and `Edit` are
    /// text tools, but bytes keep the event lossless and make binary detection a
    /// presentation concern rather than an orchestration concern.
    FileChange {
        path: PathBuf,
        #[serde(with = "opt_base64", default)]
        before: Option<Arc<[u8]>>,
        #[serde(with = "opt_base64", default)]
        after: Option<Arc<[u8]>>,
    },
}

/// Serde for optional binary payloads as base64 strings, so an `Artifact` can
/// travel in a JSON event frame without exploding into a number array.
mod opt_base64 {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(value: &Option<Arc<[u8]>>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => s.serialize_some(&STANDARD.encode(&**bytes)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Arc<[u8]>>, D::Error> {
        match Option::<String>::deserialize(d)? {
            Some(text) => STANDARD
                .decode(text.as_bytes())
                .map(|bytes| Some(Arc::from(bytes.as_slice())))
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ToolError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

/// M7: opt-in kernel confinement for the `Bash` tool (§7.6). When `Some`,
/// `Bash` runs each approved command under the `rc-sandbox` policy built from
/// `ToolCtx::allowed_roots` + `allow_net`. `None` (default) = no confinement;
/// `cargo`/`npm`/`git` keep working. Linux applies Landlock+seccomp; other
/// platforms no-op (see `rc-sandbox`). The policy is a plain struct here so
/// `rc-core` need not depend on `rc-sandbox` — the Bash tool builds the real
/// `rc_sandbox::Sandbox` from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// Allow network syscalls. `false` (default) denies them.
    pub allow_net: bool,
}

/// Per-call context. Cheap to clone (the registry + cancel token are `Arc`s);
/// the loop clones it into each concurrently-spawned tool (§4.3).
#[derive(Debug, Clone)]
pub struct ToolCtx {
    pub cwd: PathBuf,
    pub allowed_roots: Vec<PathBuf>,
    pub cancel: CancellationToken,
    pub read_registry: SharedReadRegistry,
    /// M7: the live shell state (persisted `cd`, background shells). Bash reads
    /// and updates `cwd` here; the agent loop syncs `Session::cwd` from it.
    pub shell_state: SharedShellState,
    /// M7: the `/rewind` change journal. `Write`/`Edit` snapshot prior contents
    /// here before mutating; `/rewind n` restores the last n turns.
    pub change_journal: SharedChangeJournal,
    /// M7: opt-in kernel sandbox policy for `Bash`. `None` = no confinement.
    pub sandbox: Option<SandboxPolicy>,
}

/// The tool trait (§6). Schemas are generated once and the registry caches the
/// canonical on-wire bytes (§4.6). `permission_key` is M3 and omitted here.
// clippy 1.99+ fires `double_must_use` on `async_trait`'s desugared wrapper
// (its own `#[must_use]` on a fn returning a `Future`, which is already
// must_use). Macro-generated, not ours — the allow covers the generated code.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for `parameters` (e.g. via `schemars` in rc-tools).
    fn schema(&self) -> Value;
    fn concurrency(&self) -> Concurrency {
        Concurrency::Parallel
    }
    async fn call(&self, input: Value, ctx: &ToolCtx) -> Result<ToolOutcome, ToolError>;
}
