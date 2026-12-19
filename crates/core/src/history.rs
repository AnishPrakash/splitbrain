//! The client-observed history: what each client asked for, when it asked,
//! when (if ever) it got an answer, and what the answer was.
//!
//! This is the only thing the linearizability checker looks at. It knows
//! nothing about Raft, terms or logs, exactly like a real user of the
//! database. That independence is the point: it catches bugs where Raft's
//! internal invariants all hold but clients still see wrong answers.

use crate::kv::{ClientId, KvOp};
use crate::schedule::Micros;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistOp {
    pub id: usize,
    pub client: ClientId,
    pub op: KvOp,
    /// When the client sent its first attempt.
    pub call: Micros,
    /// When the client got a definite answer. `None` means it gave up
    /// waiting: the operation may or may not have taken effect, and the
    /// checker must allow both.
    pub ret: Option<Micros>,
    /// For a get, the value read. Empty for writes.
    pub result: Option<String>,
    /// How many times the client sent it (retries after timeouts or
    /// "not leader" replies).
    pub attempts: u32,
}

impl HistOp {
    pub fn describe(&self) -> String {
        match (&self.op, &self.result) {
            (KvOp::Get { .. }, Some(v)) => format!("{} → \"{}\"", self.op.describe(), v),
            (_, Some(_)) => format!("{} → ok", self.op.describe()),
            (_, None) => format!("{} → ? (timed out)", self.op.describe()),
        }
    }
}
