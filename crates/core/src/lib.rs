//! # splitbrain-core
//!
//! A deterministic simulator for a Raft cluster, a library of injectable
//! Raft bugs, two independent bug detectors, and a hunter that searches
//! seeds for a failing run and shrinks it to its essential faults.
//!
//! Data flow of one run:
//!
//! ```text
//!   seed ──► schedule::generate ──► fault list ──┐
//!                                                ▼
//!   SimConfig ──────────────────────────────► sim::Sim ──► raft::Node × N
//!                                                │   ▲          (pure state machines)
//!                                                │   └─ network: delay/drop/dup/partition
//!                                                ├──► invariants::Monitor   (god's-eye view, every step)
//!                                                ├──► history::HistOp list  (client's-eye view)
//!                                                │        └──► checker::check (linearizability)
//!                                                └──► trace::Trace          (for the web lab)
//! ```

pub mod bugs;
pub mod checker;
pub mod history;
pub mod hunt;
pub mod invariants;
pub mod kv;
pub mod raft;
pub mod rng;
pub mod schedule;
pub mod sim;
pub mod trace;
pub mod verdict;

pub use bugs::Bug;
pub use sim::{run, RunOptions, SimConfig};
