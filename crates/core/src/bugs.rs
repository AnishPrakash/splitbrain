//! The bug catalogue: one-line mutations of a correct Raft.
//!
//! Each bug below is a real mistake people make when implementing Raft (most
//! of them show up in student labs and in production post-mortems). Each is
//! a single guarded `if` in `raft.rs`, so you can read exactly what changed.
//! The point of the lab is that none of them break anything on a quiet
//! network. They only show up under the right mix of partitions, crashes
//! and timing, which is why we hunt for them instead of waiting.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Bug {
    /// Correct Raft. The hunter should find nothing.
    None,
    /// A voter grants its vote to every candidate in a term, not just the first.
    DoubleVote,
    /// `votedFor` is kept in memory only, so a node that crashes and restarts
    /// can vote a second time in the same term.
    ForgetVote,
    /// Voters skip the "is the candidate's log at least as up to date as
    /// mine" check (Raft §5.4.1).
    NoLogFreshnessCheck,
    /// Followers accept AppendEntries without checking that the entry before
    /// the new ones matches (`prevLogIndex`/`prevLogTerm`).
    NoPrevLogCheck,
    /// The leader counts replicas of entries from *earlier* terms to decide
    /// they are committed, and skips the no-op a new leader normally appends
    /// (which would otherwise mask the mistake): Figure 8 of the Raft paper.
    CommitOldTerms,
    /// The leader answers reads from its own state without going through the
    /// log, even if it has been deposed and doesn't know yet.
    StaleRead,
    /// The leader acknowledges a write as soon as it is in its own log,
    /// before a majority has stored it.
    EarlyAck,
}

impl Bug {
    pub const ALL: [Bug; 8] = [
        Bug::None,
        Bug::DoubleVote,
        Bug::ForgetVote,
        Bug::NoLogFreshnessCheck,
        Bug::NoPrevLogCheck,
        Bug::CommitOldTerms,
        Bug::StaleRead,
        Bug::EarlyAck,
    ];

    pub fn id(&self) -> &'static str {
        match self {
            Bug::None => "none",
            Bug::DoubleVote => "double-vote",
            Bug::ForgetVote => "forget-vote",
            Bug::NoLogFreshnessCheck => "no-log-freshness-check",
            Bug::NoPrevLogCheck => "no-prev-log-check",
            Bug::CommitOldTerms => "commit-old-terms",
            Bug::StaleRead => "stale-read",
            Bug::EarlyAck => "early-ack",
        }
    }

    pub fn parse(s: &str) -> Option<Bug> {
        Bug::ALL.iter().copied().find(|b| b.id() == s)
    }

    pub fn title(&self) -> &'static str {
        match self {
            Bug::None => "Correct Raft",
            Bug::DoubleVote => "Votes twice in one term",
            Bug::ForgetVote => "Forgets its vote after a crash",
            Bug::NoLogFreshnessCheck => "Elects leaders with stale logs",
            Bug::NoPrevLogCheck => "Appends without checking the log matches",
            Bug::CommitOldTerms => "Commits old-term entries by counting (Figure 8)",
            Bug::StaleRead => "Leader serves reads without checking it is still leader",
            Bug::EarlyAck => "Acknowledges writes before they are replicated",
        }
    }

    /// What the mutation is, in one sentence.
    pub fn explanation(&self) -> &'static str {
        match self {
            Bug::None => "No mutation. This is the control: thousands of runs should all pass.",
            Bug::DoubleVote => "A node grants a vote to any candidate with a current term, even after voting for someone else, so two leaders can win the same term.",
            Bug::ForgetVote => "votedFor is not written to stable storage. After a crash and restart, a node can vote again in a term where it already voted.",
            Bug::NoLogFreshnessCheck => "Voters don't compare logs, so a node missing committed entries can become leader and overwrite them.",
            Bug::NoPrevLogCheck => "Followers append new entries without checking that the entry just before them matches the leader's, so logs silently diverge.",
            Bug::CommitOldTerms => "A new leader marks an entry from an earlier term committed once a majority has it, and skips the usual no-op. A later leader can still overwrite that \"committed\" entry (Raft paper, Figure 8).",
            Bug::StaleRead => "A leader cut off from the majority keeps answering reads from its own copy, while a new leader accepts writes it never sees.",
            Bug::EarlyAck => "The leader says \"ok\" to a write before a majority has stored it. If the leader then crashes, an acknowledged write disappears.",
        }
    }

    /// Cluster size the hunter uses by default for this bug. A forgotten vote
    /// only matters when two candidates split the electorate exactly, which
    /// happens far more often in a 3-node cluster than a 5-node one.
    pub fn suggested_nodes(&self) -> usize {
        match self {
            Bug::ForgetVote => 3,
            _ => 5,
        }
    }

    /// Which detector is expected to catch it. Some bugs break Raft's own
    /// invariants; others keep every invariant intact and are only visible
    /// to clients, which is why we need both detectors.
    pub fn caught_by(&self) -> &'static str {
        match self {
            Bug::None => "nothing (that's the point)",
            Bug::DoubleVote => "invariant monitor (Election Safety)",
            Bug::ForgetVote => "invariant monitor (Election Safety)",
            Bug::NoLogFreshnessCheck => "invariant monitor (State Machine Safety) and the history checker",
            Bug::NoPrevLogCheck => "invariant monitor (State Machine Safety)",
            Bug::CommitOldTerms => "invariant monitor (State Machine Safety)",
            Bug::StaleRead => "history checker only: every Raft invariant still holds",
            Bug::EarlyAck => "history checker only: every Raft invariant still holds",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ids_round_trip() {
        for b in Bug::ALL {
            assert_eq!(Bug::parse(b.id()), Some(b));
        }
        assert_eq!(Bug::parse("nope"), None);
    }
}
