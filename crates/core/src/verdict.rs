//! The combined verdict of both detectors for one run.

use crate::checker::LinResult;
use crate::invariants::Violation;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Stats {
    pub events: u64,
    pub messages: u64,
    pub ops_ok: usize,
    pub ops_timed_out: usize,
    pub elections: u64,
    pub max_term: u64,
    pub sim_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Verdict {
    /// True when neither detector found anything.
    pub ok: bool,
    pub invariant: Option<Violation>,
    pub linearizability: LinResult,
    pub stats: Stats,
}

impl Verdict {
    /// One-line summary, used by the CLI and the hunter.
    pub fn summary(&self) -> String {
        if let Some(v) = &self.invariant {
            format!("{} violated at {:.1} ms: {}", v.property, v.at as f64 / 1000.0, v.detail)
        } else if !self.linearizability.ok {
            format!("Linearizability violated: {}", self.linearizability.explanation)
        } else {
            format!(
                "ok: {} ops completed, {} timed out, {} elections, no violations",
                self.stats.ops_ok, self.stats.ops_timed_out, self.stats.elections
            )
        }
    }
}
