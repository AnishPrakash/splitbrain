//! The replicated state machine: a tiny key-value store.
//!
//! Raft only agrees on an ordered log of commands. This module is what the
//! commands *mean*. Every node applies committed entries, in log order, to
//! its own `KvStore`, so all correct nodes end up with identical stores.
//!
//! Keys are small integers shown as `x`, `y`, `z`, ... in the UI. Values are
//! strings, and `Append` concatenates. Append is what makes the history
//! checker sharp: if an append is lost, applied twice, or applied out of
//! order, a later `Get` returns a string no correct ordering can produce.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type ClientId = usize;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum KvOp {
    Get { key: u8 },
    Put { key: u8, value: String },
    Append { key: u8, value: String },
}

impl KvOp {
    pub fn key(&self) -> u8 {
        match self {
            KvOp::Get { key } | KvOp::Put { key, .. } | KvOp::Append { key, .. } => *key,
        }
    }
    pub fn is_read(&self) -> bool {
        matches!(self, KvOp::Get { .. })
    }
    /// Human-readable form, e.g. `append(y, "c2.7")`.
    pub fn describe(&self) -> String {
        match self {
            KvOp::Get { key } => format!("get({})", key_name(*key)),
            KvOp::Put { key, value } => format!("put({}, \"{}\")", key_name(*key), value),
            KvOp::Append { key, value } => format!("append({}, \"{}\")", key_name(*key), value),
        }
    }
}

pub fn key_name(k: u8) -> String {
    const NAMES: &[u8] = b"xyzwuv";
    if (k as usize) < NAMES.len() {
        (NAMES[k as usize] as char).to_string()
    } else {
        format!("k{k}")
    }
}

/// One entry in the Raft log carries one of these.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Command {
    /// Appended by every new leader. Committing an entry from its own term is
    /// how a leader learns which older entries are committed (Raft §5.4.2).
    Noop,
    /// A client operation, tagged with (client, seq) so retries are applied
    /// at most once.
    Client { client: ClientId, seq: u64, op: KvOp },
}

impl Command {
    pub fn describe(&self) -> String {
        match self {
            Command::Noop => "no-op".into(),
            Command::Client { client, seq, op } => format!("c{client}#{seq} {}", op.describe()),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct KvStore {
    pub data: BTreeMap<u8, String>,
    /// Client sessions: the last applied sequence number per client and the
    /// result it produced. A retried request with the same seq gets the
    /// cached result instead of being applied again. Without this, a client
    /// that retries an `append` after a timeout could append twice.
    #[serde(skip)]
    sessions: BTreeMap<ClientId, (u64, String)>,
}

impl KvStore {
    pub fn get(&self, key: u8) -> String {
        self.data.get(&key).cloned().unwrap_or_default()
    }

    /// Apply one committed command. Returns the operation's result: the
    /// value read for `get`, and the empty string for writes.
    pub fn apply(&mut self, cmd: &Command) -> Option<String> {
        let (client, seq, op) = match cmd {
            Command::Noop => return None,
            Command::Client { client, seq, op } => (*client, *seq, op),
        };
        if let Some((last_seq, last_result)) = self.sessions.get(&client) {
            if seq == *last_seq {
                return Some(last_result.clone()); // duplicate of the last request
            }
            if seq < *last_seq {
                return None; // an old request the client has already moved past
            }
        }
        let result = match op {
            KvOp::Get { key } => self.get(*key),
            KvOp::Put { key, value } => {
                self.data.insert(*key, value.clone());
                String::new()
            }
            KvOp::Append { key, value } => {
                self.data.entry(*key).or_default().push_str(value);
                String::new()
            }
        };
        self.sessions.insert(client, (seq, result.clone()));
        Some(result)
    }

    /// The cached result if `(client, seq)` was already applied.
    pub fn cached(&self, client: ClientId, seq: u64) -> Option<String> {
        match self.sessions.get(&client) {
            Some((s, r)) if *s == seq => Some(r.clone()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(client: ClientId, seq: u64, op: KvOp) -> Command {
        Command::Client { client, seq, op }
    }

    #[test]
    fn append_and_get() {
        let mut kv = KvStore::default();
        kv.apply(&cmd(0, 1, KvOp::Append { key: 0, value: "a".into() }));
        kv.apply(&cmd(1, 1, KvOp::Append { key: 0, value: "b".into() }));
        assert_eq!(kv.apply(&cmd(0, 2, KvOp::Get { key: 0 })), Some("ab".into()));
    }

    #[test]
    fn duplicate_requests_apply_once() {
        let mut kv = KvStore::default();
        let c = cmd(0, 1, KvOp::Append { key: 1, value: "a".into() });
        kv.apply(&c);
        kv.apply(&c); // a retry that also made it into the log
        assert_eq!(kv.get(1), "a");
    }

    #[test]
    fn stale_requests_are_ignored() {
        let mut kv = KvStore::default();
        kv.apply(&cmd(0, 2, KvOp::Put { key: 0, value: "new".into() }));
        assert_eq!(kv.apply(&cmd(0, 1, KvOp::Put { key: 0, value: "old".into() })), None);
        assert_eq!(kv.get(0), "new");
    }
}
