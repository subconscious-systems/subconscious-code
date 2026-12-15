//! Failover coordinator — the decision logic that ties the lease, the
//! replicated log, and the wire frames together.
//!
//! Kept deliberately synchronous and transport-free: every method takes the
//! frames that arrived (or a clock tick / link-loss event) and returns the
//! frames to send. The async node that owns the socket, the `SessionStore`, and
//! the local `Runtime` is a thin driver over this, so the failover rules
//! (heartbeat, promotion, reclaim, tail replication) are unit-testable with no
//! sockets and no sleeping.

use std::time::Instant;

use rc_core::Turn;

use crate::lease::{Lease, Role, Transition, DEFAULT_LEASE_TTL};
use crate::protocol::{NodeId, PeerFrame};
use crate::replica::{compare, fingerprint, suffix, LogFingerprint, Reconcile};

/// A local view of the replicated session log. The real node keeps this in sync
/// with its `SessionStore`; tests use it directly.
#[derive(Default, Debug)]
pub struct Log {
    turns: Vec<Turn>,
}

impl Log {
    pub fn from_turns(turns: Vec<Turn>) -> Self {
        Self { turns }
    }
    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }
    pub fn len(&self) -> usize {
        self.turns.len()
    }
    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }
    pub fn fingerprint(&self) -> LogFingerprint {
        fingerprint(&self.turns)
    }
    /// Append a locally-produced turn (leader) or a replicated one (follower).
    pub fn push(&mut self, turn: Turn) {
        self.turns.push(turn);
    }
    /// Append a replicated suffix, ignoring any already present (idempotent).
    pub fn extend_from(&mut self, from: usize, turns: &[Turn]) -> bool {
        if from == self.turns.len() {
            self.turns.extend_from_slice(turns);
            true
        } else if from < self.turns.len() {
            // Already have this prefix; accept only the genuinely new tail.
            let overlap = self.turns.len() - from;
            if overlap <= turns.len() {
                self.turns.extend_from_slice(&turns[overlap..]);
                true
            } else {
                false
            }
        } else {
            false
        }
    }
}

/// The failover brain for one node.
#[derive(Debug)]
pub struct Coordinator {
    lease: Lease,
    log: Log,
}

impl Coordinator {
    pub fn new(node: impl Into<String>, preferred: bool, now: Instant) -> Self {
        Self {
            lease: Lease::new(node, preferred, DEFAULT_LEASE_TTL, now),
            log: Log::default(),
        }
    }

    pub fn with_log(mut self, turns: Vec<Turn>) -> Self {
        self.log = Log::from_turns(turns);
        self
    }

    pub fn is_leader(&self) -> bool {
        self.lease.is_leader()
    }
    pub fn role(&self) -> Role {
        self.lease.role()
    }
    pub fn term(&self) -> crate::lease::Term {
        self.lease.term()
    }
    pub fn log(&self) -> &Log {
        &self.log
    }
    pub fn log_mut(&mut self) -> &mut Log {
        &mut self.log
    }

    /// Append a locally-produced turn. The caller is responsible for shipping
    /// it to followers (via [`Self::replicate_new`]) if we are leader.
    pub fn append_local(&mut self, turn: Turn) {
        self.log.push(turn);
    }

    /// If leader, the frames that ship the newest local turns to a follower.
    /// `announced` is how many turns the follower is known to already have.
    pub fn replicate_new(&self, announced: usize) -> Vec<PeerFrame> {
        if !self.is_leader() || announced >= self.log.len() {
            return Vec::new();
        }
        vec![PeerFrame::ReplicateTurns {
            from: announced,
            turns: suffix(self.log.turns(), announced).to_vec(),
        }]
    }

    /// Periodic tick: leader announces liveness, an expired follower campaigns.
    pub fn on_tick(&mut self, now: Instant) -> Vec<PeerFrame> {
        if self.is_leader() {
            return vec![PeerFrame::Heartbeat {
                term: self.lease.term(),
                leader: NodeId(self.lease.node().to_string()),
            }];
        }
        match self.lease.tick(now) {
            Transition::BecameLeader(term) => self.announce(term),
            _ => Vec::new(),
        }
    }

    /// The transport to the leader was lost. Promote immediately (a crash closes
    /// the socket promptly; this is safer than waiting a full TTL).
    pub fn on_link_lost(&mut self, now: Instant) -> Vec<PeerFrame> {
        match self.lease.promote_now(now) {
            Transition::BecameLeader(term) => self.announce(term),
            _ => Vec::new(),
        }
    }

    /// Handle one inbound frame, returning frames to send in response.
    pub fn on_frame(&mut self, frame: PeerFrame, now: Instant) -> Vec<PeerFrame> {
        match frame {
            PeerFrame::Heartbeat { term, leader } => {
                self.lease.observe_heartbeat(&leader.0, term, now);
                Vec::new()
            }
            PeerFrame::Promote { term, leader } => {
                self.lease.observe_heartbeat(&leader.0, term, now);
                Vec::new()
            }
            PeerFrame::Reclaim { node } => {
                // A preferred node wants to lead. Yield if we are a
                // non-preferred leader, and hand it the new term.
                match self.lease.yield_to(&node.0, now) {
                    Some(term) => vec![PeerFrame::Promote { term, leader: node }],
                    None => Vec::new(),
                }
            }
            PeerFrame::RequestTail { from } => {
                if self.is_leader() {
                    vec![PeerFrame::ReplicateTurns {
                        from,
                        turns: suffix(self.log.turns(), from).to_vec(),
                    }]
                } else {
                    Vec::new()
                }
            }
            PeerFrame::ReplicateTurns { from, turns } => {
                if !self.log.extend_from(from, &turns) {
                    tracing::warn!(
                        from,
                        count = turns.len(),
                        "replica: out-of-order tail rejected"
                    );
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Compare our log with the peer's and request the missing tail if behind.
    /// (Adopt the peer's fingerprint we were sent — e.g. in `Welcome`.)
    pub fn reconcile(&self, remote: LogFingerprint) -> Vec<PeerFrame> {
        match compare(self.log.turns(), remote) {
            Reconcile::NeedFrom(from) => vec![PeerFrame::RequestTail { from }],
            Reconcile::Diverge => {
                tracing::error!("replica: logs diverged (split-brain); refusing to merge");
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Adopt leadership at a term granted by a yielding leader.
    pub fn promote(&mut self, term: crate::lease::Term, now: Instant) -> Vec<PeerFrame> {
        match self.lease.claim(term, now) {
            Transition::BecameLeader(term) => self.announce(term),
            _ => Vec::new(),
        }
    }

    /// Ask the current leader to yield so this (preferred) node can reclaim.
    pub fn request_reclaim(&self) -> Vec<PeerFrame> {
        if self.lease.preferred() && !self.is_leader() {
            vec![PeerFrame::Reclaim {
                node: NodeId(self.lease.node().to_string()),
            }]
        } else {
            Vec::new()
        }
    }

    fn announce(&self, term: crate::lease::Term) -> Vec<PeerFrame> {
        vec![
            PeerFrame::Promote {
                term,
                leader: NodeId(self.lease.node().to_string()),
            },
            // Immediately ask for any turns the other side has that we lack.
            PeerFrame::RequestTail {
                from: self.log.len(),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::Term;
    use crate::protocol::NodeId;

    fn user(text: &str) -> Turn {
        Turn::User {
            content: text.into(),
            ts: std::time::UNIX_EPOCH,
            author: None,
        }
    }

    fn node(id: &str) -> NodeId {
        NodeId(id.to_string())
    }

    #[test]
    fn leader_heartbeats_follower_stays() {
        let now = Instant::now();
        let mut a = Coordinator::new("a", true, now);
        let mut b = Coordinator::new("b", false, now);
        // a campaigns (as if it started as leader) and heartbeats b.
        let frames = a.on_link_lost(now);
        assert!(matches!(frames[0], PeerFrame::Promote { .. }));
        for f in frames {
            b.on_frame(f, now);
        }
        assert!(!b.is_leader());
        assert_eq!(b.term(), Term(1));
    }

    #[test]
    fn follower_promotes_on_link_loss() {
        let now = Instant::now();
        let mut b = Coordinator::new("b", false, now);
        let frames = b.on_link_lost(now);
        assert!(b.is_leader());
        assert!(frames
            .iter()
            .any(|f| matches!(f, PeerFrame::Promote { .. })));
    }

    #[test]
    fn stale_leader_steps_down_on_higher_term() {
        let now = Instant::now();
        let mut a = Coordinator::new("a", true, now);
        a.on_link_lost(now); // a leads at term 1
        assert!(a.is_leader());
        // b follows a at term 1, then a goes away and b promotes to term 2.
        let mut b = Coordinator::new("b", false, now);
        b.on_frame(
            PeerFrame::Heartbeat {
                term: a.term(),
                leader: node("a"),
            },
            now,
        );
        assert!(!b.is_leader());
        b.on_link_lost(now);
        assert!(b.is_leader());
        assert_eq!(b.term(), Term(2));
        // a reconnects, sees b at the higher term, and steps down.
        a.on_frame(
            PeerFrame::Heartbeat {
                term: b.term(),
                leader: node("b"),
            },
            now,
        );
        assert!(!a.is_leader());
        assert_eq!(a.term(), Term(2));
    }

    #[test]
    fn preferred_node_reclaims_via_reclaim_frame() {
        let now = Instant::now();
        // b is leading (non-preferred).
        let mut b = Coordinator::new("b", false, now);
        b.on_link_lost(now);
        assert!(b.is_leader());
        // a is preferred and asks to reclaim.
        let mut a = Coordinator::new("a", true, now);
        let request = a.request_reclaim();
        assert_eq!(request.len(), 1);
        // b yields and grants a higher term.
        let grant = b.on_frame(request.into_iter().next().unwrap(), now);
        assert!(!b.is_leader());
        let term = match &grant[0] {
            PeerFrame::Promote { term, leader } => {
                assert_eq!(leader.0, "a");
                *term
            }
            other => panic!("expected Promote, got {other:?}"),
        };
        // a adopts leadership; b follows a at the granted (higher) term.
        assert!(a
            .promote(term, now)
            .iter()
            .any(|f| matches!(f, PeerFrame::Promote { .. })));
        assert!(a.is_leader());
        let b_term = b.term();
        b.on_frame(
            PeerFrame::Heartbeat {
                term: a.term(),
                leader: node("a"),
            },
            now,
        );
        assert_eq!(b.term(), b_term);
        assert!(!b.is_leader());
    }

    #[test]
    fn tail_replication_ships_only_the_suffix() {
        let now = Instant::now();
        let mut a = Coordinator::new("a", true, now);
        a.on_link_lost(now);
        a.append_local(user("one"));
        a.append_local(user("two"));
        let mut b = Coordinator::new("b", false, now);
        // b has turn zero only.
        b.append_local(user("zero"));
        // a: b is behind by one.
        let frames = a.replicate_new(1);
        assert_eq!(frames.len(), 1);
        match &frames[0] {
            PeerFrame::ReplicateTurns { from, turns } => {
                assert_eq!(*from, 1);
                assert_eq!(turns.len(), 1);
            }
            other => panic!("expected ReplicateTurns, got {other:?}"),
        }
        for f in a.replicate_new(1) {
            b.on_frame(f, now);
        }
        assert_eq!(b.log().len(), 2);
    }

    #[test]
    fn reconcile_requests_missing_tail() {
        let now = Instant::now();
        let mut b = Coordinator::new("b", false, now);
        b.append_local(user("one"));
        // Peer is ahead by two turns.
        let remote = Log::from_turns(vec![user("one"), user("two"), user("three")]);
        let frames = b.reconcile(remote.fingerprint());
        assert_eq!(frames.len(), 1);
        assert!(matches!(frames[0], PeerFrame::RequestTail { from: 1 }));
    }

    #[test]
    fn replicate_extends_idempotently() {
        let mut log = Log::from_turns(vec![user("a")]);
        assert!(!log.extend_from(5, &[user("x")])); // gap: refuse
        assert!(log.extend_from(1, &[user("b"), user("c")])); // exact append
        assert_eq!(log.len(), 3);
        // Re-delivery of the same tail (already present) is a no-op append.
        assert!(log.extend_from(1, &[user("b"), user("c")]));
        assert_eq!(log.len(), 3);
    }
}
