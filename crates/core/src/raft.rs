//! A Raft node as a pure, deterministic state machine.
//!
//! The node never touches a clock, a socket or a random number generator.
//! It receives an `Input` (a message or a timer firing) and returns a list
//! of `Output`s (messages to send, timers to reset, entries it applied).
//! The simulator owns time, the network and randomness.
//!
//! This split is the whole trick behind deterministic simulation testing
//! (the approach FoundationDB and TigerBeetle use): because the node has no
//! hidden inputs, a run is a pure function of the seed and the fault
//! schedule, so any failure can be replayed exactly.
//!
//! Section numbers in comments refer to the Raft paper ("In Search of an
//! Understandable Consensus Algorithm", Ongaro & Ousterhout, 2014). Every
//! place where a bug from `bugs.rs` is injected is marked `BUG:`.

use crate::bugs::Bug;
use crate::kv::{ClientId, Command, KvOp, KvStore};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub type NodeId = usize;

/// Most entries we put in one AppendEntries. Keeps messages bounded when a
/// follower is far behind.
const MAX_ENTRIES_PER_APPEND: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub term: u64,
    pub cmd: Command,
}

/// State Raft requires to survive a crash (Figure 2, "Persistent state").
/// We model every change to it as written to disk before the node replies.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Persistent {
    pub term: u64,
    pub voted_for: Option<NodeId>,
    pub log: Vec<Entry>, // log[0] is index 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Follower,
    Candidate,
    Leader,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientOutcome {
    /// The operation took effect. `value` is the read result for a get.
    Ok { value: String },
    /// Try another node. `hint` is who this node believes the leader is.
    NotLeader { hint: Option<NodeId> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Message {
    RequestVote { term: u64, last_log_index: u64, last_log_term: u64 },
    VoteReply { term: u64, granted: bool },
    AppendEntries { term: u64, prev_index: u64, prev_term: u64, entries: Vec<Entry>, leader_commit: u64 },
    /// `match_index` is the last index known to match on success; on failure
    /// `conflict_index` tells the leader where to back up to.
    AppendReply { term: u64, success: bool, match_index: u64, conflict_index: u64 },
    ClientRequest { client: ClientId, seq: u64, op: KvOp },
    ClientReply { seq: u64, outcome: ClientOutcome },
}

impl Message {
    /// Short label for the UI and the event log.
    pub fn label(&self) -> String {
        match self {
            Message::RequestVote { term, .. } => format!("RequestVote t{term}"),
            Message::VoteReply { term, granted } => format!("Vote {} t{term}", if *granted { "yes" } else { "no" }),
            Message::AppendEntries { term, entries, .. } if entries.is_empty() => format!("Heartbeat t{term}"),
            Message::AppendEntries { term, entries, .. } => format!("Append {} t{term}", entries.len()),
            Message::AppendReply { success, match_index, .. } => {
                if *success { format!("Ack {match_index}") } else { "Reject".into() }
            }
            Message::ClientRequest { op, .. } => op.describe(),
            Message::ClientReply { outcome: ClientOutcome::Ok { value }, .. } => {
                if value.is_empty() { "ok".into() } else { format!("ok \"{value}\"") }
            }
            Message::ClientReply { outcome: ClientOutcome::NotLeader { .. }, .. } => "not leader".into(),
        }
    }

    /// Message family, used by the UI to colour messages.
    pub fn kind(&self) -> &'static str {
        match self {
            Message::RequestVote { .. } | Message::VoteReply { .. } => "vote",
            Message::AppendEntries { entries, .. } if entries.is_empty() => "heartbeat",
            Message::AppendEntries { .. } | Message::AppendReply { .. } => "append",
            Message::ClientRequest { .. } | Message::ClientReply { .. } => "client",
        }
    }
}

/// Who is on the other end of a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id")]
pub enum Addr {
    Node(NodeId),
    Client(ClientId),
}

pub enum Input {
    Msg { from: Addr, msg: Message },
    ElectionTimeout,
    HeartbeatTimeout,
}

#[derive(Debug)]
pub enum Output {
    Send { to: Addr, msg: Message },
    /// Start a fresh randomized election timeout (cancelling the old one).
    ResetElectionTimer,
    /// Fire the heartbeat timer after the heartbeat interval.
    ResetHeartbeatTimer,
    /// This node applied `index` to its state machine. The invariant monitor
    /// watches these to check State Machine Safety.
    Applied { index: u64, term: u64, cmd: Command },
    /// This node won an election. The invariant monitor watches these to
    /// check Election Safety.
    BecameLeader { term: u64 },
}

pub struct Node {
    pub id: NodeId,
    pub n: usize,
    pub bug: Bug,
    pub p: Persistent,
    pub role: Role,
    pub leader_hint: Option<NodeId>,
    pub commit_index: u64,
    pub last_applied: u64,
    pub kv: KvStore,
    votes: BTreeSet<NodeId>,
    /// Peers that have answered our RequestVote this term (yes or no).
    responded: BTreeSet<NodeId>,
    next_index: Vec<u64>,
    match_index: Vec<u64>,
    /// Log index -> (term, client, seq) for requests this leader must answer
    /// once the entry is applied.
    pending: BTreeMap<u64, (u64, ClientId, u64)>,
}

impl Node {
    pub fn new(id: NodeId, n: usize, bug: Bug) -> Self {
        Node::restore(id, n, bug, Persistent::default())
    }

    /// Bring a node back after a crash. Only `Persistent` survives; the
    /// state machine is rebuilt by re-applying the log as the commit index
    /// is learned again.
    pub fn restore(id: NodeId, n: usize, bug: Bug, mut p: Persistent) -> Self {
        if bug == Bug::ForgetVote {
            // BUG: votedFor lived only in memory, so the crash erased it.
            p.voted_for = None;
        }
        Node {
            id,
            n,
            bug,
            p,
            role: Role::Follower,
            leader_hint: None,
            commit_index: 0,
            last_applied: 0,
            kv: KvStore::default(),
            votes: BTreeSet::new(),
            responded: BTreeSet::new(),
            next_index: vec![1; n],
            match_index: vec![0; n],
            pending: BTreeMap::new(),
        }
    }

    pub fn last_index(&self) -> u64 {
        self.p.log.len() as u64
    }

    pub fn term_at(&self, index: u64) -> u64 {
        if index == 0 { 0 } else { self.p.log[(index - 1) as usize].term }
    }

    fn last_term(&self) -> u64 {
        self.term_at(self.last_index())
    }

    fn majority(&self) -> usize {
        self.n / 2 + 1
    }

    fn peers(&self) -> impl Iterator<Item = NodeId> + '_ {
        (0..self.n).filter(move |&i| i != self.id)
    }

    /// Called once when the node starts (or restarts).
    pub fn start(&mut self) -> Vec<Output> {
        vec![Output::ResetElectionTimer]
    }

    pub fn step(&mut self, input: Input) -> Vec<Output> {
        let mut out = Vec::new();
        match input {
            Input::ElectionTimeout => self.on_election_timeout(&mut out),
            Input::HeartbeatTimeout => match self.role {
                Role::Leader => {
                    self.broadcast_append(&mut out);
                    out.push(Output::ResetHeartbeatTimer);
                }
                Role::Candidate => {
                    // Messages get lost: re-ask peers that haven't answered,
                    // like any RPC layer with retries would.
                    self.request_votes(&mut out);
                    out.push(Output::ResetHeartbeatTimer);
                }
                Role::Follower => {}
            },
            Input::Msg { from, msg } => self.on_message(from, msg, &mut out),
        }
        out
    }

    // ---------------------------------------------------------------- roles

    /// Any message with a newer term means we're behind: adopt the term and
    /// become a follower (§5.1). Our vote resets because it's a new term.
    fn adopt_term(&mut self, term: u64) {
        if term > self.p.term {
            self.p.term = term;
            self.p.voted_for = None;
        }
        if self.role != Role::Follower {
            self.role = Role::Follower;
            self.votes.clear();
            // Requests we were going to answer as leader: the client will
            // time out and retry with someone else. Sessions make that safe.
            self.pending.clear();
        }
    }

    fn on_election_timeout(&mut self, out: &mut Vec<Output>) {
        if self.role == Role::Leader {
            return; // leaders don't run elections; they send heartbeats
        }
        // §5.2: become a candidate in a new term and vote for ourselves.
        self.p.term += 1;
        self.role = Role::Candidate;
        self.p.voted_for = Some(self.id);
        self.leader_hint = None;
        self.votes = BTreeSet::from([self.id]);
        self.responded.clear();
        out.push(Output::ResetElectionTimer);
        if self.votes.len() >= self.majority() {
            self.become_leader(out); // single-node cluster
            return;
        }
        self.request_votes(out);
        out.push(Output::ResetHeartbeatTimer); // drives vote retries
    }

    fn request_votes(&self, out: &mut Vec<Output>) {
        let (last_log_index, last_log_term) = (self.last_index(), self.last_term());
        for peer in self.peers().filter(|p| !self.responded.contains(p)).collect::<Vec<_>>() {
            out.push(Output::Send {
                to: Addr::Node(peer),
                msg: Message::RequestVote { term: self.p.term, last_log_index, last_log_term },
            });
        }
    }

    fn become_leader(&mut self, out: &mut Vec<Output>) {
        self.role = Role::Leader;
        self.leader_hint = Some(self.id);
        self.votes.clear();
        out.push(Output::BecameLeader { term: self.p.term });
        // §8: append a no-op from our own term. Once it commits, every entry
        // before it is committed too, so we can safely serve the log.
        // BUG (CommitOldTerms): implementations that commit old entries by
        // counting usually skip this no-op too; with it in place the
        // counting mistake is almost always masked.
        if self.bug != Bug::CommitOldTerms {
            self.p.log.push(Entry { term: self.p.term, cmd: Command::Noop });
        }
        let last = self.last_index();
        // Start each peer at our last entry; the consistency check walks it back.
        self.next_index = vec![last.max(1); self.n];
        self.match_index = vec![0; self.n];
        self.match_index[self.id] = last;
        self.broadcast_append(out);
        out.push(Output::ResetHeartbeatTimer);
    }

    // ------------------------------------------------------------- messages

    fn on_message(&mut self, from: Addr, msg: Message, out: &mut Vec<Output>) {
        match (from, msg) {
            (Addr::Node(c), Message::RequestVote { term, last_log_index, last_log_term }) => {
                self.on_request_vote(c, term, last_log_index, last_log_term, out)
            }
            (Addr::Node(v), Message::VoteReply { term, granted }) => self.on_vote_reply(v, term, granted, out),
            (Addr::Node(l), Message::AppendEntries { term, prev_index, prev_term, entries, leader_commit }) => {
                self.on_append_entries(l, term, prev_index, prev_term, entries, leader_commit, out)
            }
            (Addr::Node(f), Message::AppendReply { term, success, match_index, conflict_index }) => {
                self.on_append_reply(f, term, success, match_index, conflict_index, out)
            }
            (Addr::Client(c), Message::ClientRequest { client, seq, op }) => {
                debug_assert_eq!(c, client);
                self.on_client_request(client, seq, op, out)
            }
            _ => {} // malformed or misrouted: ignore
        }
    }

    fn on_request_vote(&mut self, candidate: NodeId, term: u64, last_log_index: u64, last_log_term: u64, out: &mut Vec<Output>) {
        if term > self.p.term {
            self.adopt_term(term);
        }
        // §5.4.1: only vote for candidates whose log is at least as up to
        // date as ours, so a leader always holds every committed entry.
        let log_ok = last_log_term > self.last_term()
            || (last_log_term == self.last_term() && last_log_index >= self.last_index());
        let log_ok = log_ok || self.bug == Bug::NoLogFreshnessCheck; // BUG: skip the comparison
        // §5.2: one vote per term, first come first served.
        let vote_free = self.p.voted_for.is_none() || self.p.voted_for == Some(candidate);
        let vote_free = vote_free || self.bug == Bug::DoubleVote; // BUG: vote for everyone
        let granted = term == self.p.term && log_ok && vote_free;
        if granted {
            self.p.voted_for = Some(candidate);
            out.push(Output::ResetElectionTimer);
        }
        out.push(Output::Send { to: Addr::Node(candidate), msg: Message::VoteReply { term: self.p.term, granted } });
    }

    fn on_vote_reply(&mut self, voter: NodeId, term: u64, granted: bool, out: &mut Vec<Output>) {
        if term > self.p.term {
            self.adopt_term(term);
            return;
        }
        if self.role == Role::Candidate && term == self.p.term {
            self.responded.insert(voter);
        }
        if self.role == Role::Candidate && term == self.p.term && granted {
            self.votes.insert(voter);
            if self.votes.len() >= self.majority() {
                self.become_leader(out);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_append_entries(&mut self, leader: NodeId, term: u64, prev_index: u64, prev_term: u64, entries: Vec<Entry>, leader_commit: u64, out: &mut Vec<Output>) {
        let reject = |me: &Node, conflict_index: u64| Message::AppendReply { term: me.p.term, success: false, match_index: 0, conflict_index };
        if term < self.p.term {
            // A deposed leader. Our reply carries the newer term so it steps down.
            out.push(Output::Send { to: Addr::Node(leader), msg: reject(self, 0) });
            return;
        }
        // A current leader exists: candidates of the same term give up.
        self.adopt_term(term);
        if self.role != Role::Follower {
            self.role = Role::Follower;
        }
        self.leader_hint = Some(leader);
        out.push(Output::ResetElectionTimer);

        // §5.3 consistency check: we must already hold the entry just before
        // the new ones, with the same term. That (by induction) guarantees
        // our whole log matches the leader's up to prev_index.
        if prev_index > self.last_index() {
            let conflict = self.last_index() + 1;
            out.push(Output::Send { to: Addr::Node(leader), msg: reject(self, conflict) });
            return;
        }
        if self.term_at(prev_index) != prev_term && self.bug != Bug::NoPrevLogCheck {
            // Back up past the whole conflicting term in one step.
            let bad_term = self.term_at(prev_index);
            let mut conflict = prev_index;
            while conflict > 1 && self.term_at(conflict - 1) == bad_term {
                conflict -= 1;
            }
            out.push(Output::Send { to: Addr::Node(leader), msg: reject(self, conflict.max(1)) });
            return;
        }
        // BUG (NoPrevLogCheck): we fall through here even when the entry at
        // prev_index disagrees, splicing the leader's entries onto a log
        // that doesn't match it.

        // Append, truncating only at the first real conflict. Never truncate
        // on a match: a stale, reordered AppendEntries must not delete
        // entries a newer one already added.
        let count = entries.len() as u64;
        for (k, e) in entries.into_iter().enumerate() {
            let idx = prev_index + 1 + k as u64;
            if idx <= self.last_index() {
                if self.term_at(idx) == e.term {
                    continue;
                }
                self.p.log.truncate((idx - 1) as usize);
            }
            self.p.log.push(e);
        }
        let match_index = prev_index + count;
        // Only trust leader_commit up to what we know matches the leader.
        if leader_commit > self.commit_index {
            self.commit_index = self.commit_index.max(leader_commit.min(match_index));
        }
        self.apply_committed(out);
        out.push(Output::Send {
            to: Addr::Node(leader),
            msg: Message::AppendReply { term: self.p.term, success: true, match_index, conflict_index: 0 },
        });
    }

    fn on_append_reply(&mut self, follower: NodeId, term: u64, success: bool, match_index: u64, conflict_index: u64, out: &mut Vec<Output>) {
        if term > self.p.term {
            self.adopt_term(term);
            return;
        }
        if self.role != Role::Leader || term != self.p.term {
            return; // reply to an old term's request
        }
        if success {
            // max(): replies can arrive out of order; never move backwards.
            self.match_index[follower] = self.match_index[follower].max(match_index);
            self.next_index[follower] = self.match_index[follower] + 1;
            self.advance_commit(out);
        } else {
            let next = conflict_index.max(self.match_index[follower] + 1).max(1);
            self.next_index[follower] = next.min(self.last_index() + 1);
            self.send_append(follower, out);
        }
    }

    fn on_client_request(&mut self, client: ClientId, seq: u64, op: KvOp, out: &mut Vec<Output>) {
        let reply = |outcome| Output::Send { to: Addr::Client(client), msg: Message::ClientReply { seq, outcome } };
        if self.role != Role::Leader {
            out.push(reply(ClientOutcome::NotLeader { hint: self.leader_hint }));
            return;
        }
        if let Some(value) = self.kv.cached(client, seq) {
            out.push(reply(ClientOutcome::Ok { value })); // a retry of something already applied
            return;
        }
        if self.bug == Bug::StaleRead {
            if let KvOp::Get { key } = op {
                // BUG: answer from local state. We *think* we're leader, but
                // a partition may have produced a newer one we can't see.
                out.push(reply(ClientOutcome::Ok { value: self.kv.get(key) }));
                return;
            }
        }
        let early_ack = self.bug == Bug::EarlyAck && !op.is_read();
        self.p.log.push(Entry { term: self.p.term, cmd: Command::Client { client, seq, op } });
        let idx = self.last_index();
        self.match_index[self.id] = idx;
        if early_ack {
            // BUG: say "ok" now, before a majority has the entry.
            out.push(reply(ClientOutcome::Ok { value: String::new() }));
        } else {
            self.pending.insert(idx, (self.p.term, client, seq));
        }
        self.broadcast_append(out);
    }

    // ---------------------------------------------------------- replication

    fn broadcast_append(&mut self, out: &mut Vec<Output>) {
        for peer in self.peers().collect::<Vec<_>>() {
            self.send_append(peer, out);
        }
    }

    fn send_append(&self, peer: NodeId, out: &mut Vec<Output>) {
        let next = self.next_index[peer].clamp(1, self.last_index() + 1);
        let prev_index = next - 1;
        let end = (self.last_index() as usize).min(prev_index as usize + MAX_ENTRIES_PER_APPEND);
        let entries = self.p.log[prev_index as usize..end].to_vec();
        out.push(Output::Send {
            to: Addr::Node(peer),
            msg: Message::AppendEntries {
                term: self.p.term,
                prev_index,
                prev_term: self.term_at(prev_index),
                entries,
                leader_commit: self.commit_index,
            },
        });
    }

    /// §5.3/§5.4.2: the highest index stored on a majority is committed,
    /// but only if that entry is from the leader's current term.
    fn advance_commit(&mut self, out: &mut Vec<Output>) {
        let mut n = self.last_index();
        while n > self.commit_index {
            let replicas = self.match_index.iter().filter(|&&m| m >= n).count();
            let own_term = self.term_at(n) == self.p.term;
            let own_term = own_term || self.bug == Bug::CommitOldTerms; // BUG: Figure 8
            if replicas >= self.majority() && own_term {
                self.commit_index = n;
                break;
            }
            n -= 1;
        }
        self.apply_committed(out);
    }

    fn apply_committed(&mut self, out: &mut Vec<Output>) {
        while self.last_applied < self.commit_index {
            self.last_applied += 1;
            let index = self.last_applied;
            let entry = self.p.log[(index - 1) as usize].clone();
            let result = self.kv.apply(&entry.cmd);
            out.push(Output::Applied { index, term: entry.term, cmd: entry.cmd.clone() });
            if let Some((term, client, seq)) = self.pending.remove(&index) {
                let outcome = if term == entry.term {
                    ClientOutcome::Ok { value: result.unwrap_or_default() }
                } else {
                    ClientOutcome::NotLeader { hint: self.leader_hint } // our entry was replaced
                };
                out.push(Output::Send { to: Addr::Client(client), msg: Message::ClientReply { seq, outcome } });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sends(out: &[Output]) -> Vec<(Addr, Message)> {
        out.iter()
            .filter_map(|o| match o {
                Output::Send { to, msg } => Some((*to, msg.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn candidate_asks_everyone_for_votes() {
        let mut n = Node::new(0, 3, Bug::None);
        let out = n.step(Input::ElectionTimeout);
        assert_eq!(n.role, Role::Candidate);
        assert_eq!(n.p.term, 1);
        assert_eq!(sends(&out).len(), 2);
    }

    #[test]
    fn one_vote_per_term() {
        let mut n = Node::new(0, 3, Bug::None);
        let rv = |_c| Message::RequestVote { term: 1, last_log_index: 0, last_log_term: 0 };
        let a = n.step(Input::Msg { from: Addr::Node(1), msg: rv(1) });
        let b = n.step(Input::Msg { from: Addr::Node(2), msg: rv(2) });
        assert!(matches!(sends(&a)[0].1, Message::VoteReply { granted: true, .. }));
        assert!(matches!(sends(&b)[0].1, Message::VoteReply { granted: false, .. }));
    }

    #[test]
    fn double_vote_bug_votes_twice() {
        let mut n = Node::new(0, 3, Bug::DoubleVote);
        let rv = Message::RequestVote { term: 1, last_log_index: 0, last_log_term: 0 };
        n.step(Input::Msg { from: Addr::Node(1), msg: rv.clone() });
        let b = n.step(Input::Msg { from: Addr::Node(2), msg: rv });
        assert!(matches!(sends(&b)[0].1, Message::VoteReply { granted: true, .. }));
    }

    #[test]
    fn refuses_candidate_with_stale_log() {
        let mut n = Node::new(0, 3, Bug::None);
        n.p.log.push(Entry { term: 2, cmd: Command::Noop });
        n.p.term = 2;
        let rv = Message::RequestVote { term: 3, last_log_index: 5, last_log_term: 1 };
        let out = n.step(Input::Msg { from: Addr::Node(1), msg: rv });
        assert!(matches!(sends(&out)[0].1, Message::VoteReply { granted: false, term: 3 }));
    }

    #[test]
    fn wins_with_majority_and_appends_noop() {
        let mut n = Node::new(0, 3, Bug::None);
        n.step(Input::ElectionTimeout);
        let out = n.step(Input::Msg { from: Addr::Node(1), msg: Message::VoteReply { term: 1, granted: true } });
        assert_eq!(n.role, Role::Leader);
        assert_eq!(n.p.log.len(), 1);
        assert!(out.iter().any(|o| matches!(o, Output::BecameLeader { term: 1 })));
    }

    #[test]
    fn follower_rejects_mismatched_prev_entry() {
        let mut n = Node::new(1, 3, Bug::None);
        n.p.log.push(Entry { term: 1, cmd: Command::Noop });
        let ae = Message::AppendEntries { term: 2, prev_index: 1, prev_term: 2, entries: vec![], leader_commit: 0 };
        let out = n.step(Input::Msg { from: Addr::Node(0), msg: ae });
        assert!(matches!(sends(&out)[0].1, Message::AppendReply { success: false, .. }));
    }

    #[test]
    fn stale_append_does_not_truncate() {
        let mut n = Node::new(1, 3, Bug::None);
        let e = |t| Entry { term: t, cmd: Command::Noop };
        let ae2 = Message::AppendEntries { term: 1, prev_index: 0, prev_term: 0, entries: vec![e(1), e(1)], leader_commit: 0 };
        let ae1 = Message::AppendEntries { term: 1, prev_index: 0, prev_term: 0, entries: vec![e(1)], leader_commit: 0 };
        n.step(Input::Msg { from: Addr::Node(0), msg: ae2 });
        n.step(Input::Msg { from: Addr::Node(0), msg: ae1 }); // arrives late
        assert_eq!(n.p.log.len(), 2);
    }

    #[test]
    fn forget_vote_bug_loses_vote_on_restart() {
        let p = Persistent { term: 4, voted_for: Some(2), log: vec![] };
        assert_eq!(Node::restore(0, 3, Bug::None, p.clone()).p.voted_for, Some(2));
        assert_eq!(Node::restore(0, 3, Bug::ForgetVote, p).p.voted_for, None);
    }
}
