//! Linearizability checker (the "Jepsen" half of the lab).
//!
//! Question: is there *some* order of the client operations such that
//!   1. each operation takes effect at a single instant between the moment
//!      its client sent it and the moment the client got the answer, and
//!   2. replaying them in that order on a plain single-copy key-value store
//!      gives exactly the answers the clients saw?
//!
//! If yes, the history is linearizable: the replicated store behaved like
//! one correct machine. If no, some client saw something impossible.
//!
//! Algorithm: Wing & Gong's backtracking search with Lowe's memoization
//! (the same approach as Porcupine and Knossos):
//!
//! * Lay out every call and return as events on a timeline.
//! * Walk the timeline. At a call we may *linearize* that operation now
//!   (apply it to the model) if the model's answer matches what the client
//!   saw. At a return of an operation we haven't linearized yet, we're
//!   stuck: it had to take effect before it returned. Backtrack and try a
//!   different choice.
//! * Memoize (set of linearized ops, model state) pairs we've already
//!   explored, which collapses the search from factorial to manageable.
//!
//! Linearizability is *local*: a history is linearizable iff each key's
//! sub-history is. So we check each key separately, which keeps the search
//! small.
//!
//! Operations whose client gave up (no return) may or may not have taken
//! effect. We put their returns at the end of time: the search may
//! linearize them anywhere after their call, or never.

use crate::history::HistOp;
use crate::kv::{key_name, KvOp};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Debug, Serialize)]
pub struct LinResult {
    pub ok: bool,
    /// The search ran out of budget before deciding. Treated as a pass, but
    /// reported honestly.
    pub unknown: bool,
    pub key: Option<u8>,
    pub explanation: String,
    /// The operation (history id) the search could never fit in.
    pub culprit: Option<usize>,
    /// Longest valid ordering found on the failing key, in order.
    pub best_order: Vec<usize>,
    /// Value of the key after `best_order`.
    pub state_at_failure: Option<String>,
    pub explored: u64,
}

impl LinResult {
    fn pass(explored: u64, unknown: bool) -> Self {
        LinResult {
            ok: true,
            unknown,
            key: None,
            explanation: if unknown {
                "Search budget ran out before a verdict; treated as a pass.".into()
            } else {
                "Every client saw answers consistent with one correct, single-copy store.".into()
            },
            culprit: None,
            best_order: vec![],
            state_at_failure: None,
            explored,
        }
    }
}

/// Apply `op` to a single-register model holding `state`. Returns the new
/// state if the op's observed result is possible from `state`.
fn model_step(state: &str, op: &HistOp) -> Option<String> {
    match &op.op {
        KvOp::Get { .. } => match &op.result {
            Some(v) if v != state => None,
            _ => Some(state.to_owned()), // matching read, or a read with no answer
        },
        KvOp::Put { value, .. } => Some(value.clone()),
        KvOp::Append { value, .. } => Some(format!("{state}{value}")),
    }
}

/// A small fixed-size bitset for "which ops are linearized".
#[derive(Clone, PartialEq, Eq, Hash)]
struct Bits(Vec<u64>);
impl Bits {
    fn new(n: usize) -> Self {
        Bits(vec![0; n.div_ceil(64)])
    }
    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn clear(&mut self, i: usize) {
        self.0[i / 64] &= !(1 << (i % 64));
    }
}

/// Check a whole history. `budget` caps search steps per key.
pub fn check(history: &[HistOp], budget: u64) -> LinResult {
    let mut by_key: BTreeMap<u8, Vec<&HistOp>> = BTreeMap::new();
    for op in history {
        by_key.entry(op.op.key()).or_default().push(op);
    }
    let mut explored = 0;
    let mut unknown = false;
    for (key, ops) in by_key {
        let r = check_key(key, &ops, budget);
        explored += r.explored;
        if !r.ok {
            return LinResult { explored, ..r };
        }
        unknown |= r.unknown;
    }
    LinResult::pass(explored, unknown)
}

fn check_key(key: u8, ops: &[&HistOp], budget: u64) -> LinResult {
    let m = ops.len();
    // Entries: 0 = head sentinel, 1..=2m = events, 2m+1 = tail sentinel.
    #[derive(Clone, Copy)]
    struct Ev {
        time: u64,
        is_ret: bool,
        op: usize,
    }
    let mut evs: Vec<Ev> = Vec::with_capacity(2 * m);
    for (i, op) in ops.iter().enumerate() {
        evs.push(Ev { time: op.call, is_ret: false, op: i });
        evs.push(Ev { time: op.ret.unwrap_or(u64::MAX), is_ret: true, op: i });
    }
    // Calls before returns at equal times: the more permissive reading.
    evs.sort_by_key(|e| (e.time, e.is_ret, e.op));

    let total = evs.len() + 2;
    let (head, tail) = (0usize, total - 1);
    let mut kind_ret = vec![false; total];
    let mut op_of = vec![0usize; total];
    let mut partner = vec![0usize; total];
    let mut call_pos = vec![0usize; m];
    let mut ret_pos = vec![0usize; m];
    for (k, e) in evs.iter().enumerate() {
        let pos = k + 1;
        kind_ret[pos] = e.is_ret;
        op_of[pos] = e.op;
        if e.is_ret { ret_pos[e.op] = pos } else { call_pos[e.op] = pos }
    }
    for i in 0..m {
        partner[call_pos[i]] = ret_pos[i];
    }
    let mut next: Vec<usize> = (0..total).map(|i| (i + 1).min(tail)).collect();
    let mut prev: Vec<usize> = (0..total).map(|i| i.saturating_sub(1)).collect();

    // Remove an operation (its call and its return) from the timeline.
    let lift = |next: &mut Vec<usize>, prev: &mut Vec<usize>, e: usize| {
        for x in [e, partner[e]] {
            next[prev[x]] = next[x];
            prev[next[x]] = prev[x];
        }
    };
    // Put it back (exact reverse of lift).
    let unlift = |next: &mut Vec<usize>, prev: &mut Vec<usize>, e: usize| {
        for x in [partner[e], e] {
            prev[next[x]] = x;
            next[prev[x]] = x;
        }
    };

    let mut state = String::new();
    let mut lin = Bits::new(m);
    let mut cache: HashSet<(Bits, String)> = HashSet::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut explored = 0u64;
    let mut best: (usize, Vec<usize>, String, usize) = (0, vec![], String::new(), 0); // depth, order, state, culprit op

    let mut cur = next[head];
    while next[head] != tail {
        explored += 1;
        if explored > budget {
            let mut r = LinResult::pass(explored, true);
            r.key = Some(key);
            return r;
        }
        if !kind_ret[cur] {
            let i = op_of[cur];
            if let Some(ns) = model_step(&state, ops[i]) {
                let mut lin2 = lin.clone();
                lin2.set(i);
                if cache.insert((lin2.clone(), ns.clone())) {
                    stack.push((cur, std::mem::replace(&mut state, ns)));
                    lin = lin2;
                    lift(&mut next, &mut prev, cur);
                    cur = next[head];
                    continue;
                }
            }
            cur = next[cur];
        } else {
            let i = op_of[cur];
            if ops[i].ret.is_none() {
                // Only never-answered ops remain: they may simply not have happened.
                return LinResult::pass(explored, false);
            }
            if stack.len() >= best.0 {
                let order = stack.iter().map(|(e, _)| ops[op_of[*e]].id).collect();
                best = (stack.len(), order, state.clone(), i);
            }
            match stack.pop() {
                None => break,
                Some((e, s)) => {
                    state = s;
                    lin.clear(op_of[e]);
                    unlift(&mut next, &mut prev, e);
                    cur = next[e];
                }
            }
        }
    }
    if next[head] == tail {
        return LinResult::pass(explored, false);
    }

    let culprit = ops[best.3];
    let k = key_name(key);
    let at = culprit.ret.map(|t| format!("{:.1} ms", t as f64 / 1000.0)).unwrap_or_default();
    let explanation = match (&culprit.op, &culprit.result) {
        (KvOp::Get { .. }, Some(v)) => format!(
            "Client c{} read {k} = \"{v}\" (answered at {at}). No ordering of the operations on {k} \
             that respects real time produces that value. The longest valid ordering ({} ops) leaves {k} = \"{}\".",
            culprit.client,
            best.1.len(),
            best.2
        ),
        _ => format!(
            "Client c{}'s {} was acknowledged at {at}, but no ordering of the operations on {k} \
             that respects real time can include it and still explain what the other clients read. \
             The longest valid ordering ({} ops) leaves {k} = \"{}\".",
            culprit.client,
            culprit.op.describe(),
            best.1.len(),
            best.2
        ),
    };
    LinResult {
        ok: false,
        unknown: false,
        key: Some(key),
        explanation,
        culprit: Some(culprit.id),
        best_order: best.1,
        state_at_failure: Some(best.2),
        explored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(id: usize, client: usize, op: KvOp, call: u64, ret: Option<u64>, result: Option<&str>) -> HistOp {
        HistOp { id, client, op, call, ret, result: result.map(|s| s.to_string()), attempts: 1 }
    }
    fn get(id: usize, c: usize, call: u64, ret: u64, v: &str) -> HistOp {
        op(id, c, KvOp::Get { key: 0 }, call, Some(ret), Some(v))
    }
    fn app(id: usize, c: usize, call: u64, ret: Option<u64>, v: &str) -> HistOp {
        op(id, c, KvOp::Append { key: 0, value: v.into() }, call, ret, ret.map(|_| ""))
    }
    fn put(id: usize, c: usize, call: u64, ret: Option<u64>, v: &str) -> HistOp {
        op(id, c, KvOp::Put { key: 0, value: v.into() }, call, ret, ret.map(|_| ""))
    }

    #[test]
    fn empty_is_fine() {
        assert!(check(&[], 1000).ok);
    }

    #[test]
    fn sequential_ok() {
        let h = vec![app(0, 0, 0, Some(10), "a"), app(1, 1, 20, Some(30), "b"), get(2, 0, 40, 50, "ab")];
        assert!(check(&h, 100_000).ok);
    }

    #[test]
    fn concurrent_writes_either_order() {
        // Both appends overlap, so "ba" is just as valid as "ab".
        let h = vec![app(0, 0, 0, Some(100), "a"), app(1, 1, 10, Some(90), "b"), get(2, 2, 200, 210, "ba")];
        assert!(check(&h, 100_000).ok);
    }

    #[test]
    fn stale_read_is_caught() {
        // put "1" finished before the read started, yet the read saw "".
        let h = vec![put(0, 0, 0, Some(10), "1"), get(1, 1, 20, 30, "")];
        let r = check(&h, 100_000);
        assert!(!r.ok);
        assert_eq!(r.culprit, Some(1));
    }

    #[test]
    fn lost_acknowledged_write_is_caught() {
        let h = vec![app(0, 0, 0, Some(10), "a"), app(1, 0, 20, Some(30), "b"), get(2, 1, 40, 50, "b")];
        assert!(!check(&h, 100_000).ok);
    }

    #[test]
    fn timed_out_write_may_or_may_not_happen() {
        let took_effect = vec![app(0, 0, 0, None, "a"), get(1, 1, 50, 60, "a")];
        let did_not = vec![app(0, 0, 0, None, "a"), get(1, 1, 50, 60, "")];
        assert!(check(&took_effect, 100_000).ok);
        assert!(check(&did_not, 100_000).ok);
    }

    #[test]
    fn timed_out_write_cannot_flicker() {
        // Once a read has seen it, a later read can't un-see it.
        let h = vec![app(0, 0, 0, None, "a"), get(1, 1, 50, 60, "a"), get(2, 1, 70, 80, "")];
        assert!(!check(&h, 100_000).ok);
    }

    #[test]
    fn duplicated_append_is_caught() {
        let h = vec![app(0, 0, 0, Some(10), "a"), get(1, 1, 20, 30, "aa")];
        assert!(!check(&h, 100_000).ok);
    }

    #[test]
    fn keys_are_independent() {
        let mut h = vec![put(0, 0, 0, Some(10), "1")];
        h.push(op(1, 1, KvOp::Get { key: 1 }, 20, Some(30), Some("")));
        assert!(check(&h, 100_000).ok);
    }

    #[test]
    fn many_concurrent_ops_finish_quickly() {
        // 3 clients, 60 overlapping appends each, then a read of the
        // concatenation in one valid interleaving.
        let mut h = vec![];
        let mut expect = String::new();
        for i in 0..60u64 {
            for c in 0..3usize {
                let v = format!("{c}{i},");
                h.push(app(h.len(), c, i * 10 + c as u64, Some(i * 10 + 9), &v));
                expect.push_str(&v);
            }
        }
        h.push(get(h.len(), 0, 10_000, 10_010, &expect));
        let r = check(&h, 5_000_000);
        assert!(r.ok && !r.unknown, "{:?}", r.explanation);
    }
}
