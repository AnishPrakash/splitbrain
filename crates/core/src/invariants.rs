//! The invariant monitor: watches every step of the run with a god's-eye
//! view of all nodes and flags the first moment a Raft safety property
//! breaks (Raft paper, Figure 3).
//!
//! * Election Safety: at most one leader can be elected in a given term.
//! * State Machine Safety: if a server has applied a log entry at a given
//!   index, no other server will ever apply a different entry for that index.
//!
//! These catch protocol bugs at the exact step they happen, which is what
//! the time-travel view jumps to. They can't catch bugs where Raft is
//! internally consistent but clients are lied to; that's the history
//! checker's job.

use crate::kv::Command;
use crate::raft::NodeId;
use crate::schedule::Micros;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize)]
pub struct Violation {
    /// "Election Safety" or "State Machine Safety".
    pub property: String,
    pub detail: String,
    pub at: Micros,
    /// Index of the trace step where it happened (when recording).
    pub step: usize,
    pub nodes: Vec<NodeId>,
}

#[derive(Default)]
pub struct Monitor {
    leaders: BTreeMap<u64, NodeId>,
    applied: BTreeMap<u64, (u64, Command, NodeId)>,
    pub violation: Option<Violation>,
}

impl Monitor {
    pub fn on_leader(&mut self, node: NodeId, term: u64, at: Micros, step: usize) {
        match self.leaders.get(&term) {
            Some(&other) if other != node => self.flag(Violation {
                property: "Election Safety".into(),
                detail: format!("n{node} and n{other} were both elected leader of term {term}"),
                at,
                step,
                nodes: vec![other, node],
            }),
            Some(_) => {}
            None => {
                self.leaders.insert(term, node);
            }
        }
    }

    pub fn on_applied(&mut self, node: NodeId, index: u64, term: u64, cmd: &Command, at: Micros, step: usize) {
        match self.applied.get(&index) {
            // Same command under a different term is harmless (the state
            // machines still agree), so only a different command counts.
            Some((t, c, other)) if c != cmd => {
                let detail = format!(
                    "n{other} applied [{}] at index {index} (term {t}), but n{node} applied [{}] (term {term}) at the same index",
                    c.describe(),
                    cmd.describe()
                );
                let nodes = vec![*other, node];
                self.flag(Violation { property: "State Machine Safety".into(), detail, at, step, nodes });
            }
            Some(_) => {}
            None => {
                self.applied.insert(index, (term, cmd.clone(), node));
            }
        }
    }

    fn flag(&mut self, v: Violation) {
        if self.violation.is_none() {
            self.violation = Some(v); // keep the first: that's where it went wrong
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_leaders_same_term() {
        let mut m = Monitor::default();
        m.on_leader(1, 3, 0, 0);
        m.on_leader(1, 3, 5, 1); // same node again is fine
        assert!(m.violation.is_none());
        m.on_leader(2, 3, 9, 2);
        assert_eq!(m.violation.unwrap().property, "Election Safety");
    }

    #[test]
    fn different_entries_same_index() {
        let mut m = Monitor::default();
        m.on_applied(0, 1, 1, &Command::Noop, 0, 0);
        m.on_applied(1, 1, 1, &Command::Noop, 0, 1);
        assert!(m.violation.is_none());
        m.on_applied(2, 1, 2, &Command::Noop, 0, 2); // same command, other term: harmless
        assert!(m.violation.is_none());
        let put = Command::Client { client: 0, seq: 1, op: crate::kv::KvOp::Put { key: 0, value: "a".into() } };
        m.on_applied(3, 1, 2, &put, 0, 3);
        assert_eq!(m.violation.unwrap().property, "State Machine Safety");
    }
}
