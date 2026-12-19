//! The bug hunter: search seeds for a failing run, then shrink it.
//!
//! 1. **Search.** Run seeds `start, start+1, ...` in parallel on every core.
//!    Each run is fast (no trace) and stops at the first invariant
//!    violation. We report the *smallest* failing seed, and every seed below
//!    it is guaranteed to have been tried, so the answer doesn't depend on
//!    how threads were scheduled.
//!
//! 2. **Shrink.** A failing run usually has a dozen faults, most of them
//!    irrelevant. Delta debugging: delete one fault at a time and keep the
//!    deletion if the run still fails the same way. Repeat until no single
//!    deletion keeps it failing. What's left is the story of the bug, often
//!    two or three faults.
//!
//! 3. **Record.** Re-run the minimized schedule once with full tracing for
//!    the web lab's time-travel view.

use crate::schedule::Fault;
use crate::sim::{run, RunOptions, SimConfig};
use crate::trace::Trace;
use crate::verdict::Verdict;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Debug, Serialize)]
pub struct HuntReport {
    pub found: bool,
    pub seed: Option<u64>,
    /// Seeds tested: up to and including the failing one, or all of them.
    pub runs: u64,
    pub search_ms: u64,
    pub shrink_runs: u64,
    pub shrink_ms: u64,
    pub original_faults: Vec<Fault>,
    pub minimized_faults: Vec<Fault>,
    /// Which detector caught it: "invariant" or "linearizability".
    pub caught_by: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<Trace>,
}

/// What kind of failure a verdict shows, so shrinking keeps the *same* bug
/// instead of wandering to a different one.
fn signature(v: &Verdict) -> Option<String> {
    if let Some(i) = &v.invariant {
        Some(format!("invariant:{}", i.property))
    } else if !v.linearizability.ok {
        Some("linearizability".into())
    } else {
        None
    }
}

/// Search `max_runs` seeds from `template.seed` upward. `progress` is called
/// with the number of runs finished (roughly every 64 runs).
pub fn hunt(template: &SimConfig, max_runs: u64, threads: usize, record: bool, progress: &(dyn Fn(u64) + Sync)) -> HuntReport {
    let start = template.seed;
    let next = AtomicU64::new(start);
    let best = AtomicU64::new(u64::MAX);
    let done = AtomicU64::new(0);
    let t0 = Instant::now();
    let threads = threads.max(1);

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= start.saturating_add(max_runs) || seed >= best.load(Ordering::Relaxed) {
                    break;
                }
                let cfg = SimConfig { seed, faults: None, ..template.clone() };
                let r = run(&cfg, RunOptions { record: false, stop_on_violation: true });
                if !r.verdict.ok {
                    best.fetch_min(seed, Ordering::Relaxed);
                }
                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                if d.is_multiple_of(64) {
                    progress(d);
                }
            });
        }
    });
    let runs = done.load(Ordering::Relaxed);
    let search_ms = t0.elapsed().as_millis() as u64;
    let found = best.load(Ordering::Relaxed);
    if found == u64::MAX {
        return HuntReport {
            found: false,
            seed: None,
            runs,
            search_ms,
            shrink_runs: 0,
            shrink_ms: 0,
            original_faults: vec![],
            minimized_faults: vec![],
            caught_by: None,
            summary: format!("No violation in {runs} runs."),
            trace: None,
        };
    }

    // Report how many seeds it took to reach the failure, not how many runs
    // the threads happened to start: that number is reproducible.
    let runs = found - start + 1;
    let cfg = SimConfig { seed: found, faults: None, ..template.clone() };
    let original = cfg.schedule();
    let t1 = Instant::now();
    let (minimized, shrink_runs) = shrink(&cfg, original.clone());
    let shrink_ms = t1.elapsed().as_millis() as u64;
    let final_cfg = SimConfig { faults: Some(minimized.clone()), ..cfg };
    let r = run(&final_cfg, RunOptions { record, stop_on_violation: false });
    let caught_by = signature(&r.verdict).map(|s| if s.starts_with("invariant") { "invariant".into() } else { "linearizability".into() });
    HuntReport {
        found: true,
        seed: Some(found),
        runs,
        search_ms,
        shrink_runs,
        shrink_ms,
        original_faults: original,
        minimized_faults: minimized,
        caught_by,
        summary: r.verdict.summary(),
        trace: r.trace,
    }
}

/// Greedy one-at-a-time delta debugging over the fault list.
pub fn shrink(cfg: &SimConfig, faults: Vec<Fault>) -> (Vec<Fault>, u64) {
    let fails_as = |f: &[Fault]| {
        let c = SimConfig { faults: Some(f.to_vec()), ..cfg.clone() };
        signature(&run(&c, RunOptions { record: false, stop_on_violation: false }).verdict)
    };
    let mut runs = 1;
    let Some(target) = fails_as(&faults) else { return (faults, runs) };
    let mut cur = faults;
    loop {
        let mut changed = false;
        let mut i = cur.len();
        while i > 0 {
            i -= 1;
            let mut candidate = cur.clone();
            candidate.remove(i);
            runs += 1;
            if fails_as(&candidate).as_deref() == Some(target.as_str()) {
                cur = candidate;
                changed = true;
            }
        }
        if !changed {
            return (cur, runs);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bugs::Bug;

    fn quick(bug: Bug, runs: u64) -> HuntReport {
        hunt(&SimConfig { seed: 1, bug, ..Default::default() }, runs, 4, false, &|_| {})
    }

    #[test]
    fn correct_raft_survives() {
        let r = quick(Bug::None, 300);
        assert!(!r.found, "correct Raft failed: seed {:?}: {}", r.seed, r.summary);
    }

    #[test]
    fn finds_double_vote_and_shrinks() {
        let r = quick(Bug::DoubleVote, 500);
        assert!(r.found);
        assert!(r.minimized_faults.len() <= r.original_faults.len());
        assert_eq!(r.caught_by.as_deref(), Some("invariant"));
    }

    #[test]
    fn hunt_is_deterministic() {
        let a = quick(Bug::StaleRead, 500);
        let b = quick(Bug::StaleRead, 500);
        assert_eq!(a.seed, b.seed);
        assert_eq!(a.minimized_faults, b.minimized_faults);
    }
}
