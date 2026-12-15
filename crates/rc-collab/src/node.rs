//! Node driver: connects a [`Coordinator`] to a peer over a [`PeerLink`].
//!
//! `drive` is the async loop every node runs: it pumps inbound frames through
//! the coordinator, sends the frames the coordinator produces, fires heartbeats
//! on a timer, and promotes on transport loss. It is transport-agnostic —
//! [`TcpLink`] is the real socket, and tests use an in-memory duplex — so the
//! failover behaviour is exercised end-to-end without a TUI or a model.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use rc_rt::{AgentEvent, PeerStatus, RuntimeControl};

use crate::coordinator::Coordinator;
use crate::protocol::PeerFrame;

/// A bidirectional link to the peer.
#[async_trait]
pub trait PeerLink: Send {
    async fn send(&mut self, frame: &PeerFrame) -> anyhow::Result<()>;
    /// `None` means the link is gone (peer closed or errored).
    async fn recv(&mut self) -> Option<PeerFrame>;
}

/// The real socket link: length-delimited JSON frames over TCP (see
/// [`crate::codec`]). Wraps a connected stream; the caller owns accept/connect.
pub struct TcpLink {
    reader: tokio::io::ReadHalf<tokio::net::TcpStream>,
    writer: tokio::io::WriteHalf<tokio::net::TcpStream>,
}

impl TcpLink {
    pub fn new(stream: tokio::net::TcpStream) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self { reader, writer }
    }

    pub async fn connect(addr: &str) -> anyhow::Result<Self> {
        let stream = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| anyhow::anyhow!("connect {addr}: {e}"))?;
        stream.set_nodelay(true).ok();
        Ok(Self::new(stream))
    }
}

#[async_trait]
impl PeerLink for TcpLink {
    async fn send(&mut self, frame: &PeerFrame) -> anyhow::Result<()> {
        crate::codec::write_frame(&mut self.writer, frame)
            .await
            .map_err(Into::into)
    }
    async fn recv(&mut self) -> Option<PeerFrame> {
        crate::codec::read_frame(&mut self.reader)
            .await
            .ok()
            .flatten()
    }
}

/// Why the drive loop stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum DriveExit {
    /// The link dropped; the coordinator has been promoted to leader.
    PromotedOnLinkLoss,
    /// `stop` was signalled (graceful shutdown).
    Stopped,
}

/// Run the failover loop until the link drops or `stop` fires.
///
/// On transport loss the coordinator promotes immediately (a crash closes the
/// socket promptly), `on_promote` is invoked so the node can activate its local
/// runtime, and the loop returns [`DriveExit::PromotedOnLinkLoss`]. The caller
/// then reconnects and reconciles.
pub async fn drive<L>(
    coordinator: &mut Coordinator,
    link: &mut L,
    heartbeat: Duration,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut on_promote: impl FnMut(&Coordinator),
) -> anyhow::Result<DriveExit>
where
    L: PeerLink + ?Sized,
{
    let mut ticker = tokio::time::interval(heartbeat);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;

            _ = stop.changed() => {
                if *stop.borrow() {
                    return Ok(DriveExit::Stopped);
                }
            }

            frame = link.recv() => {
                match frame {
                    Some(frame) => {
                        for out in coordinator.on_frame(frame, Instant::now()) {
                            link.send(&out).await?;
                        }
                    }
                    None => {
                        for out in coordinator.on_link_lost(Instant::now()) {
                            link.send(&out).await?;
                        }
                        on_promote(coordinator);
                        return Ok(DriveExit::PromotedOnLinkLoss);
                    }
                }
            }

            _ = ticker.tick() => {
                let was_leader = coordinator.is_leader();
                let out = coordinator.on_tick(Instant::now());
                for frame in &out {
                    link.send(frame).await?;
                }
                if !was_leader && coordinator.is_leader() {
                    on_promote(coordinator);
                }
            }
        }
    }
}

/// Publish this node's leadership/term to the TUI via a `Peer` status event, so
/// the status line reflects failover.
pub fn announce_role(control: &RuntimeControl, coordinator: &Coordinator) {
    let role = if coordinator.is_leader() {
        "leader"
    } else {
        "follower"
    };
    control.emit(AgentEvent::Peer(PeerStatus {
        role: role.to_string(),
        connected: true,
        detail: format!("term {}", coordinator.term().0),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::Coordinator;
    use crate::lease::Term;
    use crate::protocol::NodeId;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct Duplex {
        tx: mpsc::UnboundedSender<PeerFrame>,
        rx: mpsc::UnboundedReceiver<PeerFrame>,
    }

    impl Duplex {
        fn pair() -> (Self, Self) {
            let (a_tx, a_rx) = mpsc::unbounded_channel();
            let (b_tx, b_rx) = mpsc::unbounded_channel();
            (Duplex { tx: a_tx, rx: b_rx }, Duplex { tx: b_tx, rx: a_rx })
        }
    }

    #[async_trait]
    impl PeerLink for Duplex {
        async fn send(&mut self, frame: &PeerFrame) -> anyhow::Result<()> {
            let _ = self.tx.send(frame.clone());
            Ok(())
        }
        async fn recv(&mut self) -> Option<PeerFrame> {
            self.rx.recv().await
        }
    }

    fn node(id: &str) -> NodeId {
        NodeId(id.to_string())
    }

    /// The drive loop consumes a heartbeat (staying follower), then promotes the
    /// instant the peer's end of the link is dropped.
    #[tokio::test]
    async fn drive_promotes_on_link_loss() {
        let (mut a_link, mut b_link) = Duplex::pair();
        a_link
            .send(&PeerFrame::Heartbeat {
                term: Term(1),
                leader: node("a"),
            })
            .await
            .unwrap();

        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let promoted = Arc::new(AtomicBool::new(false));
        let flag = promoted.clone();

        let task = tokio::spawn(async move {
            let mut b = Coordinator::new("b", false, Instant::now());
            let exit = drive(
                &mut b,
                &mut b_link,
                Duration::from_millis(1000),
                stop_rx,
                move |c| {
                    if c.is_leader() {
                        flag.store(true, Ordering::SeqCst);
                    }
                },
            )
            .await
            .unwrap();
            (exit, b)
        });

        // Give the loop a moment to process the heartbeat as a follower.
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Drop the peer end: recv() returns None -> promote.
        drop(a_link);

        let (exit, coordinator) = task.await.unwrap();
        assert_eq!(exit, DriveExit::PromotedOnLinkLoss);
        assert!(promoted.load(Ordering::SeqCst));
        assert!(coordinator.is_leader());
    }

    /// Graceful stop returns without promoting.
    #[tokio::test]
    async fn drive_stops_on_signal() {
        let (_a_link, mut b_link) = Duplex::pair();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            let mut b = Coordinator::new("b", false, Instant::now());
            drive(
                &mut b,
                &mut b_link,
                Duration::from_millis(1000),
                stop_rx,
                |_| {},
            )
            .await
            .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        stop_tx.send(true).unwrap();
        assert_eq!(task.await.unwrap(), DriveExit::Stopped);
    }
}
