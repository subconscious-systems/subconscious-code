//! Host side: accept clients, forward the live event stream, inject their
//! actions into the local runtime, and publish peer status.

use std::net::SocketAddr;

use rc_rt::{AgentEvent, PeerStatus, RuntimeControl, UserAction};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::codec::{constant_time_eq, read_frame, write_frame};
use crate::config::{CollabConfig, SessionMeta};
use crate::protocol::{NodeId, PeerFrame, COLLAB_PROTOCOL_VERSION};

/// A running listener. Dropping it does not stop the task; call [`abort`] to
/// stop accepting (in practice the process exits with the session).
///
/// [`abort`]: CollabServer::abort
pub struct CollabServer {
    pub local_addr: SocketAddr,
    handle: JoinHandle<()>,
}

impl CollabServer {
    pub fn abort(&self) {
        self.handle.abort();
    }
}

/// Bind `config.bind` and serve the session. `control` is a clone of the local
/// runtime's control handle (actions in, events out). Returns once listening.
pub async fn serve(
    config: CollabConfig,
    meta: SessionMeta,
    control: RuntimeControl,
) -> anyhow::Result<CollabServer> {
    config.ensure_bindable()?;
    let listener = TcpListener::bind(&config.bind)
        .await
        .map_err(|error| anyhow::anyhow!("failed to bind {}: {error}", config.bind))?;
    let local_addr = listener.local_addr()?;
    tracing::info!(%local_addr, node = %config.node, "collab host listening");

    let handle = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    let control = control.clone();
                    let token = config.token.clone();
                    let meta = meta.clone();
                    tokio::spawn(async move {
                        if let Err(error) = handle_client(stream, peer, token, meta, control).await
                        {
                            tracing::warn!(%peer, error = %error, "collab client ended");
                        }
                    });
                }
                Err(error) => tracing::warn!(error = %error, "collab accept failed"),
            }
        }
    });

    Ok(CollabServer { local_addr, handle })
}

async fn handle_client(
    stream: TcpStream,
    peer: SocketAddr,
    token: String,
    meta: SessionMeta,
    control: RuntimeControl,
) -> anyhow::Result<()> {
    stream.set_nodelay(true).ok();
    let (mut reader, mut writer) = tokio::io::split(stream);

    // Handshake: authenticate the very first frame.
    let (protocol, peer_token, node) = match read_frame(&mut reader).await? {
        Some(PeerFrame::Hello {
            protocol,
            token,
            node,
        }) => (protocol, token, node),
        Some(_) => {
            let _ = write_frame(
                &mut writer,
                &PeerFrame::Error {
                    reason: "expected hello".into(),
                },
            )
            .await;
            return Ok(());
        }
        None => return Ok(()),
    };

    if protocol != COLLAB_PROTOCOL_VERSION {
        reject(
            &mut writer,
            format!("protocol {protocol} does not match {COLLAB_PROTOCOL_VERSION}"),
        )
        .await;
        return Ok(());
    }
    if !constant_time_eq(peer_token.as_bytes(), token.as_bytes()) {
        reject(&mut writer, "invalid token".to_string()).await;
        return Ok(());
    }

    let history = load_history(meta.session_path.as_deref());
    write_frame(
        &mut writer,
        &PeerFrame::Welcome {
            protocol: COLLAB_PROTOCOL_VERSION,
            host: NodeId(meta.node.clone()),
            session_id: meta.session_id.clone(),
            history,
            initial_mode: meta.initial_mode,
            model_name: meta.model.clone(),
            cwd: meta.cwd.clone(),
        },
    )
    .await?;
    control.emit(AgentEvent::Peer(PeerStatus {
        role: "host".into(),
        connected: true,
        detail: format!("{} @ {peer}", node.0),
    }));
    tracing::info!(%peer, node = %node.0, "collab client joined");

    // Per-connection event view. `subscribe` mints an independent subscriber.
    let mut events = control.subscribe();
    let mut seq: u64 = 0;
    loop {
        tokio::select! {
            frame = read_frame(&mut reader) => {
                match frame {
                    Ok(Some(PeerFrame::Action { action })) => {
                        control.action(attribute_action(action, &node.0));
                    }
                    Ok(Some(PeerFrame::Ping { nonce })) => {
                        if write_frame(&mut writer, &PeerFrame::Pong { nonce }).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(PeerFrame::Pong { .. })) => {}
                    Ok(Some(PeerFrame::Bye { .. })) | Ok(None) => break,
                    Ok(Some(_)) => {}
                    Err(error) => {
                        tracing::debug!(%peer, error = %error, "collab read error");
                        break;
                    }
                }
            }
            event = events.recv() => {
                match event {
                    Some(Ok(event)) => {
                        seq = seq.wrapping_add(1);
                        if write_frame(&mut writer, &PeerFrame::Event { seq, event }).await.is_err() {
                            break;
                        }
                    }
                    // This viewer fell behind the broadcast; it will miss the
                    // gap but the stream stays coherent from here on.
                    Some(Err(missed)) => tracing::warn!(%peer, missed, "collab viewer lagged"),
                    None => break,
                }
            }
        }
    }

    control.emit(AgentEvent::Peer(PeerStatus {
        role: "host".into(),
        connected: false,
        detail: node.0.clone(),
    }));
    tracing::info!(%peer, node = %node.0, "collab client left");
    Ok(())
}

async fn reject<W>(writer: &mut W, reason: String)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    tracing::warn!(reason = %reason, "collab handshake rejected");
    let _ = write_frame(writer, &PeerFrame::Error { reason }).await;
}

/// Tag a remote prompt with its author so the persisted `Turn::User` (and the
/// `UserPrompt` echo every viewer sees) records who submitted it. Other
/// actions pass through unchanged.
fn attribute_action(action: UserAction, node: &str) -> UserAction {
    match action {
        UserAction::Submit(prompt) => UserAction::RemoteSubmit {
            prompt,
            author: rc_core::Author {
                node: node.to_string(),
                label: None,
            },
        },
        other => other,
    }
}

/// Read the host's session JSONL fresh — it flushes after every turn, so this
/// is the current transcript. A missing/empty/unreadable file yields an empty
/// history (a brand-new session, or an ephemeral one).
fn load_history(path: Option<&std::path::Path>) -> Vec<rc_core::Turn> {
    path.and_then(|path| rc_session::load(path).ok())
        .map(|session| session.messages)
        .unwrap_or_default()
}
