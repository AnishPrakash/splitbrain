//! End-to-end checks of the whole pipeline (simulator → detectors → hunter).
//! Run with `cargo test --release`: the debug build is ~10x slower.
//!
//! These tests are the lab's own credibility:
//! * the control (correct Raft) must survive many adversarial runs, or every
//!   "bug found" would be meaningless;
//! * every injected bug must be found, by the detector we claim catches it;
//! * replaying the minimized schedule against correct Raft must pass, which
//!   shows the failure comes from the bug and not from the faults.

use splitbrain_core::bugs::Bug;
use splitbrain_core::hunt::hunt;
use splitbrain_core::sim::{run, RunOptions, SimConfig};

fn threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

#[test]
fn correct_raft_survives_2000_adversarial_runs() {
    for nodes in [3, 5] {
        let r = hunt(&SimConfig { seed: 1, nodes, ..Default::default() }, 1000, threads(), false, &|_| {});
        assert!(!r.found, "correct Raft failed on {nodes} nodes, seed {:?}: {}", r.seed, r.summary);
    }
}

fn expect_found(bug: Bug, budget: u64, detector: &str) {
    let cfg = SimConfig { seed: 1, bug, nodes: bug.suggested_nodes(), ..Default::default() };
    let r = hunt(&cfg, budget, threads(), false, &|_| {});
    assert!(r.found, "{} not found in {budget} runs", bug.id());
    assert_eq!(r.caught_by.as_deref(), Some(detector), "{}: {}", bug.id(), r.summary);
    assert!(r.minimized_faults.len() <= r.original_faults.len());

    // Same seed, same minimized faults, correct Raft: must pass.
    let control = SimConfig { seed: r.seed.unwrap(), bug: Bug::None, faults: Some(r.minimized_faults.clone()), ..cfg };
    let v = run(&control, RunOptions::default()).verdict;
    assert!(v.ok, "control failed for {}: {}", bug.id(), v.summary());
}

#[test]
fn finds_double_vote() {
    expect_found(Bug::DoubleVote, 2_000, "invariant");
}

#[test]
fn finds_no_log_freshness_check() {
    expect_found(Bug::NoLogFreshnessCheck, 2_000, "invariant");
}

#[test]
fn finds_no_prev_log_check() {
    expect_found(Bug::NoPrevLogCheck, 2_000, "invariant");
}

#[test]
fn finds_stale_read_with_history_checker_only() {
    expect_found(Bug::StaleRead, 2_000, "linearizability");
}

#[test]
fn finds_early_ack_with_history_checker_only() {
    expect_found(Bug::EarlyAck, 2_000, "linearizability");
}

#[test]
fn finds_figure_8() {
    expect_found(Bug::CommitOldTerms, 20_000, "invariant");
}

#[test]
fn finds_forgotten_vote() {
    expect_found(Bug::ForgetVote, 40_000, "invariant");
}
