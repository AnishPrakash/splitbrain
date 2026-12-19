//! The flight recorder: everything the web lab needs to replay a run.
//!
//! A trace is a list of steps (one per event the simulator processed) plus
//! every message's flight (sent at, arrives at, what happened to it). To
//! keep traces small, a step only carries the nodes it changed, and a log
//! only when it changed, compressed to runs of terms. The browser rebuilds
//! full state at every step with one forward pass, which makes scrubbing
//! backwards in time instant.

use crate::history::HistOp;
use crate::raft::{Addr, NodeId, Role};
use crate::schedule::Micros;
use crate::sim::SimConfig;
use crate::verdict::Verdict;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct NodeView {
    pub id: NodeId,
    pub up: bool,
    pub role: Role,
    pub term: u64,
    pub voted_for: Option<NodeId>,
    pub leader_hint: Option<NodeId>,
    pub commit: u64,
    pub applied: u64,
    pub log_len: u64,
    /// Run-length encoded log terms: `[[term, count], ...]`. Present only
    /// when the log changed in this step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<Vec<[u64; 2]>>,
    /// Values of every key in this node's state machine.
    pub kv: Vec<String>,
    pub clock_pct: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Step {
    pub t: Micros,
    /// deliver | drop | election-timeout | heartbeat | client | fault | crash
    pub kind: String,
    pub actor: Option<Addr>,
    pub text: String,
    /// Message flight this step delivered or dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<NodeView>,
    /// Partition groups, present when they changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition: Option<Vec<usize>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MsgFlight {
    pub id: usize,
    pub from: Addr,
    pub to: Addr,
    pub kind: &'static str,
    pub label: String,
    pub sent: Micros,
    pub arrive: Micros,
    /// in-flight | delivered | dropped | partitioned | crashed
    pub fate: &'static str,
    pub duplicate: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Trace {
    pub config: SimConfig,
    pub steps: Vec<Step>,
    pub msgs: Vec<MsgFlight>,
    pub history: Vec<HistOp>,
    pub verdict: Verdict,
    pub end: Micros,
}

pub fn rle_terms(terms: impl Iterator<Item = u64>) -> Vec<[u64; 2]> {
    let mut out: Vec<[u64; 2]> = Vec::new();
    for t in terms {
        match out.last_mut() {
            Some(last) if last[0] == t => last[1] += 1,
            _ => out.push([t, 1]),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn rle() {
        assert_eq!(super::rle_terms([1, 1, 2, 3, 3, 3].into_iter()), vec![[1, 2], [2, 1], [3, 3]]);
        assert!(super::rle_terms(std::iter::empty()).is_empty());
    }
}
