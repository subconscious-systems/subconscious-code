//! Leader lease for a two-node replicated session.
//!
//! Only one node drives the agent at a time. A monotone [`Term`] orders
//! leadership: a node that observes a heartbeat at a higher term adopts it and
//! steps down, so a returning stale leader cannot keep driving. A follower
//! campaigns (bumps the term and takes leadership) when its lease on the
//! current leader expires or the transport to it is lost.
//!
//! This is a *lease*, not consensus: with exactly two nodes there is no
//! majority, so an asymmetric network partition can let both nodes believe they
//! lead for up to one TTL. That window is bounded and, on a Tailscale mesh, a
//! crash closes the connection promptly (so the follower promotes on transport
//! loss, not on mere silence). Genuine concurrent edits during that window are
//! caught later by [`crate::replica::compare`] as a divergence rather than
//! silently merged. A third witness would remove the window; it is out of scope.
//!
//! All time is injected (`now: Instant`) so the state machine is deterministic
//! and unit-testable without sleeping.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How often a leader sends heartbeats.
pub const DEFAULT_HEARTBEAT: Duration = Duration::from_millis(500);
/// How long a follower waits without contact before campaigning.
pub const DEFAULT_LEASE_TTL: Duration = Duration::from_millis(2500);

/// A monotone leadership epoch. Higher wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Term(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Leader,
    Follower,
}

/// A leadership change the caller must act on (send a `Promote`, stop driving).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transition {
    None,
    /// This node just became leader at this term; broadcast `Promote`.
    BecameLeader(Term),
    /// This node stepped down to follower; stop driving immediately.
    SteppedDown(Term),
}

/// Per-node lease state.
#[derive(Debug)]
pub struct Lease {
    node: String,
    /// Whether this node should reclaim leadership when it can (the original
    /// host). A non-preferred leader yields on request.
    preferred: bool,
    term: Term,
    role: Role,
    leader: Option<String>,
    last_contact: Instant,
    ttl: Duration,
}

impl Lease {
    pub fn new(node: impl Into<String>, preferred: bool, ttl: Duration, now: Instant) -> Self {
        Self {
            node: node.into(),
            preferred,
            term: Term(0),
            role: Role::Follower,
            leader: None,
            last_contact: now,
            ttl,
        }
    }

    pub fn node(&self) -> &str {
        &self.node
    }
    pub fn term(&self) -> Term {
        self.term
    }
    pub fn role(&self) -> Role {
        self.role
    }
    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }
    pub fn leader(&self) -> Option<&str> {
        self.leader.as_deref()
    }
    pub fn preferred(&self) -> bool {
        self.preferred
    }

    fn campaign(&mut self, now: Instant) -> Transition {
        self.term = Term(self.term.0 + 1);
        self.role = Role::Leader;
        self.leader = Some(self.node.clone());
        self.last_contact = now;
        Transition::BecameLeader(self.term)
    }

    /// Record a heartbeat (or any authoritative observation of `leader` at
    /// `term`). Returns a transition if this forces us to step down.
    pub fn observe_heartbeat(&mut self, leader: &str, term: Term, now: Instant) -> Transition {
        if term < self.term {
            // A stale leader from an older term; ignore it entirely.
            return Transition::None;
        }
        let stepped_down = self.role == Role::Leader && leader != self.node;
        self.term = term;
        self.leader = Some(leader.to_string());
        self.last_contact = now;
        if stepped_down {
            self.role = Role::Follower;
            Transition::SteppedDown(self.term)
        } else {
            Transition::None
        }
    }

    /// Periodic check. A follower whose lease expired campaigns.
    pub fn tick(&mut self, now: Instant) -> Transition {
        if self.role == Role::Leader {
            return Transition::None;
        }
        if now.duration_since(self.last_contact) >= self.ttl {
            self.campaign(now)
        } else {
            Transition::None
        }
    }

    /// Promote immediately because the transport to the leader was lost (a
    /// crash closes the socket promptly; this is safer than waiting a full TTL).
    pub fn promote_now(&mut self, now: Instant) -> Transition {
        if self.role == Role::Leader {
            return Transition::None;
        }
        self.campaign(now)
    }

    /// A preferred node (`claimant`) asked to reclaim leadership. If we are a
    /// non-preferred leader, step down and endorse the claimant at a higher term.
    /// Returns the new term the claimant should adopt.
    pub fn yield_to(&mut self, claimant: &str, now: Instant) -> Option<Term> {
        if self.role != Role::Leader || self.preferred || claimant == self.node {
            return None;
        }
        self.term = Term(self.term.0 + 1);
        self.role = Role::Follower;
        self.leader = Some(claimant.to_string());
        self.last_contact = now;
        Some(self.term)
    }

    /// Adopt leadership at a term granted by a yielding leader (the claimant's
    /// side of [`yield_to`]).
    pub fn claim(&mut self, term: Term, now: Instant) -> Transition {
        self.term = term;
        self.role = Role::Leader;
        self.leader = Some(self.node.clone());
        self.last_contact = now;
        Transition::BecameLeader(term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn follower_campaigns_after_ttl() {
        let start = t0();
        let mut lease = Lease::new("a", false, DEFAULT_LEASE_TTL, start);
        assert_eq!(lease.tick(start), Transition::None);
        let later = start + DEFAULT_LEASE_TTL;
        assert_eq!(lease.tick(later), Transition::BecameLeader(Term(1)));
        assert!(lease.is_leader());
    }

    #[test]
    fn heartbeat_prevents_campaign() {
        let start = t0();
        let mut lease = Lease::new("b", false, DEFAULT_LEASE_TTL, start);
        let t = start + DEFAULT_LEASE_TTL - Duration::from_millis(1);
        assert_eq!(lease.observe_heartbeat("a", Term(3), t), Transition::None);
        assert_eq!(lease.tick(start + DEFAULT_LEASE_TTL), Transition::None);
        assert_eq!(lease.term(), Term(3));
        assert_eq!(lease.leader(), Some("a"));
    }

    #[test]
    fn higher_term_forces_leader_to_step_down() {
        let start = t0();
        let mut lease = Lease::new("a", true, DEFAULT_LEASE_TTL, start);
        lease.tick(start + DEFAULT_LEASE_TTL); // a becomes leader at term 1
        assert!(lease.is_leader());
        let tr = lease.observe_heartbeat("b", Term(5), start);
        assert_eq!(tr, Transition::SteppedDown(Term(5)));
        assert!(!lease.is_leader());
        assert_eq!(lease.leader(), Some("b"));
    }

    #[test]
    fn stale_heartbeat_is_ignored() {
        let start = t0();
        let mut lease = Lease::new("a", false, DEFAULT_LEASE_TTL, start);
        lease.observe_heartbeat("b", Term(4), start);
        assert_eq!(
            lease.observe_heartbeat("c", Term(2), start),
            Transition::None
        );
        assert_eq!(lease.term(), Term(4));
        assert_eq!(lease.leader(), Some("b"));
    }

    #[test]
    fn preferred_node_reclaims_from_non_preferred_leader() {
        let start = t0();
        // b leads (non-preferred).
        let mut b = Lease::new("b", false, DEFAULT_LEASE_TTL, start);
        b.tick(start + DEFAULT_LEASE_TTL);
        assert!(b.is_leader());
        let term = b
            .yield_to("a", start)
            .expect("b should yield to preferred a");
        assert_eq!(term, Term(2));
        assert!(!b.is_leader());
        // a adopts the granted term.
        let mut a = Lease::new("a", true, DEFAULT_LEASE_TTL, start);
        assert_eq!(a.claim(term, start), Transition::BecameLeader(Term(2)));
        assert!(a.is_leader());
    }

    #[test]
    fn preferred_leader_does_not_yield() {
        let start = t0();
        let mut a = Lease::new("a", true, DEFAULT_LEASE_TTL, start);
        a.tick(start + DEFAULT_LEASE_TTL);
        assert!(a.is_leader());
        assert_eq!(a.yield_to("b", start), None);
        assert!(a.is_leader());
    }

    #[test]
    fn split_brain_resolves_by_higher_term() {
        let start = t0();
        // a leads at term 1.
        let mut a = Lease::new("a", true, DEFAULT_LEASE_TTL, start);
        a.tick(start + DEFAULT_LEASE_TTL); // term 1, leader
        assert_eq!(a.term(), Term(1));
        // b follows a at term 1 ...
        let mut b = Lease::new("b", false, DEFAULT_LEASE_TTL, start);
        b.observe_heartbeat("a", Term(1), start);
        assert!(!b.is_leader());
        // ... then loses a and promotes to term 2 (both now think they lead).
        assert_eq!(b.promote_now(start), Transition::BecameLeader(Term(2)));
        assert!(a.is_leader());
        assert!(b.is_leader());
        // On reconnect a (term 1) sees b at term 2 and steps down.
        assert_eq!(
            a.observe_heartbeat("b", b.term(), start),
            Transition::SteppedDown(Term(2))
        );
        assert!(!a.is_leader());
        assert!(b.is_leader());
    }

    #[test]
    fn promote_now_is_noop_for_leader() {
        let start = t0();
        let mut a = Lease::new("a", true, DEFAULT_LEASE_TTL, start);
        a.tick(start + DEFAULT_LEASE_TTL);
        let term = a.term();
        assert_eq!(a.promote_now(start), Transition::None);
        assert_eq!(a.term(), term);
    }
}
