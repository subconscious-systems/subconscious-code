//! Client side: connect, handshake, then drive a [`RemoteRuntime`].

use rc_core::{AgentMode, Turn};
use rc_rt::AgentEvent;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc};

use crate::codec::{read_frame, write_frame};
use crate::protocol::{NodeId, PeerFrame, COLLAB_PROTOCOL_VERSION};
use crate::remote::{ClientOut, RemoteRuntime};

/// The result of a successful join: display facts for the TUI plus the runtime
/// the TUI drives.
pub struct ClientSession {
    pub host: NodeId,
    pub session_id: String,
    pub history: Vec<Turn>,
    pub initial_mode: AgentMode,
    pub model_name: String,
    pub cwd: String,
    pub runtime: RemoteRuntime,
}

/// The port the host listens on when `/session share` doesn't pin one.
pub const DEFAULT_COLLAB_PORT: u16 = 8790;

/// Fill in the default port when `addr` has none, so a bare `100.x.y.z` (or a
/// MagicDNS name like `spark-39f8.boston-ph.ts.net`) works without the user
/// typing `:8790`. An explicit `host:port` is left untouched.
pub fn normalize_addr(addr: &str) -> String {
    let addr = addr.trim();
    if addr.is_empty() {
        return format!("127.0.0.1:{DEFAULT_COLLAB_PORT}");
    }
    // Bracketed IPv6 without a port, e.g. `[::1]` → append.
    if addr.starts_with('[') && !addr.contains("]:") {
        return format!("{addr}:{DEFAULT_COLLAB_PORT}");
    }
    // A trailing `:<all-digits>` is an explicit port; anything else gets the default.
    if let Some((_, port)) = addr.rsplit_once(':') {
        if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            return addr.to_string();
        }
    }
    format!("{addr}:{DEFAULT_COLLAB_PORT}")
}

/// Connect to a host and complete the handshake. Returns once `Welcome` is in,
/// so the caller can construct the TUI with the host's history and display
/// facts before the first frame.
pub async fn connect(addr: &str, token: &str, node: &str) -> anyhow::Result<ClientSession> {
    let addr = normalize_addr(addr);
    let stream = TcpStream::connect(&addr)
        .await
        .map_err(|error| anyhow::anyhow!("failed to connect to {addr}: {error}"))?;
    stream.set_nodelay(true).ok();
    let (mut reader, mut writer) = tokio::io::split(stream);

    write_frame(
        &mut writer,
        &PeerFrame::Hello {
            protocol: COLLAB_PROTOCOL_VERSION,
            token: token.to_string(),
            node: NodeId(node.to_string()),
        },
    )
    .await?;

    let (host, session_id, history, initial_mode, model_name, cwd) =
        match read_frame(&mut reader).await? {
            Some(PeerFrame::Welcome {
                host,
                session_id,
                history,
                initial_mode,
                model_name,
                cwd,
                ..
            }) => (host, session_id, history, initial_mode, model_name, cwd),
            Some(PeerFrame::Error { reason }) => {
                anyhow::bail!("host rejected join: {reason}");
            }
            _ => anyhow::bail!("unexpected handshake reply from host"),
        };

    let (events_tx, _) = broadcast::channel::<AgentEvent>(1024);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ClientOut>();
    let events_for_task = events_tx.clone();

    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                frame = read_frame(&mut reader) => {
                    match frame {
                        Ok(Some(PeerFrame::Event { event, .. })) => {
                            let _ = events_for_task.send(event);
                        }
                        Ok(Some(PeerFrame::Ping { nonce })) => {
                            if write_frame(&mut writer, &PeerFrame::Pong { nonce }).await.is_err() {
                                break;
                            }
                        }
                        Ok(Some(PeerFrame::Bye { reason })) => {
                            tracing::info!(reason = %reason, "host closed the session");
                            break;
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => break,
                        Err(error) => {
                            tracing::warn!(error = %error, "collab read error");
                            break;
                        }
                    }
                }
                command = out_rx.recv() => {
                    match command {
                        Some(ClientOut::Action(action)) => {
                            if write_frame(&mut writer, &PeerFrame::Action { action }).await.is_err() {
                                break;
                            }
                        }
                        Some(ClientOut::Bye) | None => {
                            let _ = write_frame(
                                &mut writer,
                                &PeerFrame::Bye { reason: "client leaving".into() },
                            )
                            .await;
                            break;
                        }
                    }
                }
            }
        }
        // Tell the local TUI the peer is gone (and stop any further rendering).
        let _ = events_for_task.send(AgentEvent::Peer(rc_rt::PeerStatus {
            role: "client".into(),
            connected: false,
            detail: "host disconnected".into(),
        }));
    });

    let runtime = RemoteRuntime::new(events_tx, out_tx, task, host.0.clone());
    Ok(ClientSession {
        host,
        session_id,
        history,
        initial_mode,
        model_name,
        cwd,
        runtime,
    })
}

#[cfg(test)]
mod tests {
    use super::normalize_addr;

    #[test]
    fn bare_host_gets_the_default_port() {
        assert_eq!(normalize_addr("192.0.2.10"), "192.0.2.10:8790");
        assert_eq!(
            normalize_addr("spark-39f8.boston-ph.ts.net"),
            "spark-39f8.boston-ph.ts.net:8790"
        );
        assert_eq!(normalize_addr(" 192.0.2.10 "), "192.0.2.10:8790");
    }

    #[test]
    fn explicit_port_is_preserved() {
        assert_eq!(
            normalize_addr("192.0.2.10:9000"),
            "192.0.2.10:9000"
        );
        assert_eq!(normalize_addr("[::1]:8790"), "[::1]:8790");
    }

    #[test]
    fn bracketed_ipv6_without_port_gets_one() {
        assert_eq!(normalize_addr("[::1]"), "[::1]:8790");
    }
}
