//! Session-log reconciliation for a replicated session.
//!
//! The durable conversation is an append-only `Vec<Turn>` (the session JSONL).
//! Two replicas of the same session may drift while one is offline; on
//! reconnect they compare a cheap [`LogFingerprint`] and bring the lagging side
//! up to date by shipping the missing **suffix** of turns.
//!
//! This is sound because a leader lease (see [`crate::lease`]) keeps at most one
//! writer at a time, so the two logs are always prefixes of one another — never
//! interleaved. The one case we cannot merge is a genuine split-brain (both
//! extended independently); [`compare`] reports that as [`Reconcile::Diverge`]
//! and the caller refuses rather than silently corrupting the log.

use rc_core::Turn;
use serde::{Deserialize, Serialize};

/// A cheap identity for a log's prefix: how many turns, and a hash of the last
/// turn's serialized bytes. `None` tail means the empty log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogFingerprint {
    pub len: usize,
    pub tail: Option<[u8; 32]>,
}

/// Hash of one turn's canonical JSON bytes.
fn turn_hash(turn: &Turn) -> Option<[u8; 32]> {
    serde_json::to_vec(turn)
        .ok()
        .map(|bytes| *blake3::hash(&bytes).as_bytes())
}

/// Fingerprint of a whole log (only the last turn's hash is retained).
pub fn fingerprint(turns: &[Turn]) -> LogFingerprint {
    LogFingerprint {
        len: turns.len(),
        tail: turns.last().and_then(turn_hash),
    }
}

/// What a replica should do given its local log and a peer's fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconcile {
    /// Identical; nothing to do.
    UpToDate,
    /// We are ahead: send `local[from..]` to the peer.
    SendFrom(usize),
    /// We are behind: request the peer's turns from our length onward.
    NeedFrom(usize),
    /// Same length but different tail — independent histories (split-brain).
    /// Refuse to merge; a human or a fresh term must resolve it.
    Diverge,
}

/// Compare a local log against a peer's fingerprint.
///
/// When we are ahead we verify the peer's tail matches our own prefix before
/// offering to serve, so a stale/mismatched fingerprint is caught as
/// [`Reconcile::Diverge`] rather than silently truncated.
pub fn compare(local: &[Turn], remote: LogFingerprint) -> Reconcile {
    match remote.len.cmp(&local.len()) {
        std::cmp::Ordering::Equal => {
            if fingerprint(local) == remote {
                Reconcile::UpToDate
            } else {
                Reconcile::Diverge
            }
        }
        std::cmp::Ordering::Less => {
            // Peer is behind. Its fingerprint must match our prefix.
            if remote.len == 0 {
                return Reconcile::SendFrom(0);
            }
            if fingerprint(&local[..remote.len]) == remote {
                Reconcile::SendFrom(remote.len)
            } else {
                Reconcile::Diverge
            }
        }
        std::cmp::Ordering::Greater => {
            // Peer is ahead, so we are behind; ask for the tail.
            Reconcile::NeedFrom(local.len())
        }
    }
}

/// The turns to ship for `Reconcile::SendFrom(from)`, or an empty slice if the
/// index is out of range.
pub fn suffix(local: &[Turn], from: usize) -> &[Turn] {
    if from <= local.len() {
        &local[from..]
    } else {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_core::Turn;

    fn user(text: &str) -> Turn {
        Turn::User {
            content: text.into(),
            ts: std::time::UNIX_EPOCH,
            author: None,
        }
    }

    #[test]
    fn identical_logs_are_up_to_date() {
        let a = vec![user("one"), user("two")];
        let b = a.clone();
        assert_eq!(compare(&a, fingerprint(&b)), Reconcile::UpToDate);
    }

    #[test]
    fn behind_requests_the_tail() {
        let local = vec![user("one")];
        let remote = vec![user("one"), user("two")];
        assert_eq!(
            compare(&local, fingerprint(&remote)),
            Reconcile::NeedFrom(1)
        );
    }

    #[test]
    fn ahead_serves_the_tail() {
        let local = vec![user("one"), user("two"), user("three")];
        let remote = vec![user("one")];
        assert_eq!(
            compare(&local, fingerprint(&remote)),
            Reconcile::SendFrom(1)
        );
        assert_eq!(suffix(&local, 1).len(), 2);
    }

    #[test]
    fn empty_peer_gets_the_whole_log() {
        let local = vec![user("a"), user("b")];
        assert_eq!(compare(&local, fingerprint(&[])), Reconcile::SendFrom(0));
    }

    #[test]
    fn same_length_different_tail_diverges() {
        let local = vec![user("one"), user("mine")];
        let remote = vec![user("one"), user("theirs")];
        assert_eq!(compare(&local, fingerprint(&remote)), Reconcile::Diverge);
    }

    #[test]
    fn mismatched_prefix_diverges() {
        // Peer claims a prefix we don't share, despite being shorter.
        let local = vec![user("mine"), user("two")];
        let remote = vec![user("theirs")];
        assert_eq!(compare(&local, fingerprint(&remote)), Reconcile::Diverge);
    }

    #[test]
    fn suffix_out_of_range_is_empty() {
        let local = vec![user("a")];
        assert!(suffix(&local, 5).is_empty());
    }
}
