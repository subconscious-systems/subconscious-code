# Architecture

Subconscious Code separates the agent loop, provider protocol, tools,
permissions, persistence, and presentation into small Rust crates. The CLI is
the composition root; lower layers do not depend on the terminal UI.

## One turn

```text
user input
   │
   ▼
context assembly ── session history, AGENTS.md, @files, tool schemas
   │
   ▼
request transport ── DLR when explicitly/default-eligible, otherwise JSON
   │
   ▼
OpenAI-compatible /v1/chat/completions endpoint
   │                         │
   │ streamed final text     └─ streamed tool calls
   │                                      │
   │                                      ▼
   │                         permission pass, then execution
   │                                      │
   └──────────────────────────────────────┘
                    repeat until final answer
```

Each completed event is persisted incrementally. A crash may lose the active
partial turn, but it does not corrupt the readable session prefix.

## Crate boundaries

| Crate | Responsibility |
| --- | --- |
| `rc-cli` | CLI parsing and construction of the complete application |
| `rc-tui` | Ratatui frontend, composer, menus, transcript, and prompts |
| `rc-rt` | Runtime actions, bounded/coalesced events, cancellation, persistence handoff |
| `rc-core` | Provider-independent agent/tool loop and turn model |
| `rc-proto` | OpenAI wire types, one-pass bodies, DLR client, retries, SSE decoding |
| `rc-ctx` | Context assembly, memory discovery, and `@file` expansion |
| `rc-tools` | Read/search/list/write/append/edit/Bash implementations |
| `rc-perm` | Permission modes, rules, Bash parsing, and path containment |
| `rc-session` | JSONL sessions, resume, rewind metadata, and content-addressed snapshots |
| `rc-collab` | Session sharing: a peer protocol over TCP, runtime event fan-out, and leader-lease failover primitives |
| `rc-config` | Layered settings and secret-safe API-key resolution |
| `rc-sandbox` | Linux Landlock/seccomp policy; no-op elsewhere |
| `rc-tokenize` | Context-size estimation for observability |
| `rc-algebra` | Hashing and state primitives used by the runtime and DLR path |
| `rc-collab` | Shared-session transport: a host serves the live event stream and injects attributed remote prompts; a joiner drives the TUI against a `RemoteRuntime` |

`rc-mcp`, `rc-hooks`, and `rc-skills` reserve future boundaries; they do not yet
provide user-facing integrations.

## Data ownership

- `rc-session::Session` is the durable conversation source of truth.
- Wire messages are fresh projections and are not stored as a second history.
- Large text bodies use shared `Arc<str>` allocations across projections.
- Requests at or below 8 MiB use immutable in-memory bytes; larger requests use
  an immutable temporary spool.
- A retry reuses the exact encoded body instead of rebuilding application state.
- Tool-result projection can be bounded without deleting the complete session
  or file-change artifact.

## Tool scheduling

The permission pass is sequential and follows model order. Approved tools then
run by declared concurrency class:

- Reads and searches may run concurrently.
- Writes and edits run serially in model order.
- Bash is exclusive.

Results return to the model in its original call order, independent of actual
completion order.

## DLR transport

DLR is application-layer append-log replication. It changes the client-to-edge
request representation, not the model API:

```text
sc ── small append frame ──► DLR sidecar
                              │ reconstruct complete request
                              ▼
                     /v1/chat/completions gateway or SGLang
                              │
                              └── unbuffered SSE ──► sc
```

The sidecar durably ACKs receiver state before the client discards retry data.
Safe `auto` mode falls back only when capability discovery fails before DLR is
active. It never replays an accepted model invocation through JSON.

DLR complements SGLang RadixAttention: DLR reduces WAN upload, while prefix/KV
caching reduces repeated model prefill. The deployable sidecar needs only an
OpenAI-compatible upstream and requires no SGLang fork.

## Collaboration (view + prompt)

`rc-collab` shares one live session between two machines on a Tailscale network
(direct tailnet reachability; no cloud broker). Phase A scope is **view +
prompt**:

- One node is the **host**: it owns the agent, the session JSONL, the workspace,
  and the model credential. `marathon collab host` runs the normal interactive
  path plus a TCP listener.
- The other node is a **client**: `marathon collab join <host:port>` runs no
  agent and writes nothing to disk. It renders the host's live event stream and
  forwards prompts the user types. A joined prompt is injected on the host as
  `UserAction::RemoteSubmit { prompt, author }`, so the persisted `Turn::User`
  and the `UserPrompt` echo every viewer sees carry the submitter's identity.

Events fan out through the runtime's broadcast: `RuntimeControl::subscribe`
mints one independent view per client, and a joining client is seeded with the
host's current transcript (read fresh from the session file, which flushes after
every turn) before the live stream begins. The host refuses to bind a
non-loopback address without a shared token (`SC_COLLAB_TOKEN`).

Out of scope for Phase A (future work): replicating the **working tree** the
agent edits — only the conversation is shared, so keep the repo in sync with
git/Syncthing.

## Failover engine

`rc-collab` also contains the mechanics for offline failover (two replicas, one
driving at a time), built as pure, unit-tested pieces separate from the socket
and the TUI:

- `lease` — a monotone-`Term` leader lease. A follower campaigns when its lease
  expires or the transport to the leader is lost; a higher term forces a stale
  leader to step down; a preferred node reclaims by having a non-preferred
  leader yield. With exactly two nodes there is no quorum, so an asymmetric
  partition can let both believe they lead for up to one TTL — bounded, and
  caught later as a log divergence rather than silently merged.
- `replica` — append-only log reconciliation over a `(len, blake3-of-last-turn)`
  fingerprint: the lagging side requests the missing suffix; independent
  histories are reported as `Diverge` and refused.
- `coordinator` — the decision logic (heartbeat, promote, reclaim, serve/
  apply tail) as a synchronous state machine, so failover rules are provable
  without sockets or sleeping.
- `node` — `PeerLink` + `drive`, the async loop that pumps frames through the
  coordinator and promotes on link loss; tested over an in-memory duplex.

The engine is not yet wired into the `marathon` CLI/TUI (no seamless in-TUI
promotion or TCP `PeerLink` binding), and the working tree is still not
replicated — that wiring is the remaining work.

## Collaboration

A session can be *shared* so another machine joins the same agent conversation.
`rc-collab` sits above `rc-rt` (the runtime stays network-agnostic) and speaks a
length-delimited JSON frame protocol over TCP — direct connections, so it works
on a LAN or a Tailscale tailnet with no NAT traversal.

```text
  Host (owns Session, Runtime, workspace, model key)     Peer (remote TUI)
  ┌────────────────────────────────────────────┐         ┌──────────────┐
  │ Runtime ── pump ── driver ── Session         │  frames │ RemoteRuntime│
  │     │ events (fanned out to N subscribers)   │◄───────►│  (rc-tui)    │
  │     └─ rc-collab server (TcpListener)        │  TCP    └──────────────┘
  └────────────────────────────────────────────┘
```

The TUI drives it with `/session share` (starts the listener and prints a
paste-ready `host:port#token` handle) and `/session connect <addr>` (joins as a
remote-runtime client). The host streams its events to every subscriber; a
joiner's prompt is routed back through the host's normal pump, so the
one-turn-at-a-time and permission rules are unchanged.

The failover layer (`rc-collab::lease`/`replica`/`coordinator`/`node`) adds a
leader lease with term/epoch, an append-only log reconciliation via
`(len, blake3-of-last-turn)` fingerprints, and a `PeerLink` driver that promotes
a follower the instant its link drops. This is the groundwork for one machine to
keep working while the other is offline and to reconcile on return.

## Security boundaries

Permission prompts are policy, while the optional Linux sandbox is kernel
confinement. They are deliberately separate. The hard-deny floor rejects known
catastrophic shell forms even in auto/bypass operation, but it is not a complete
substitute for running untrusted tasks in an isolated VM or container.

See [SECURITY.md](../SECURITY.md) for reporting and deployment guidance.
