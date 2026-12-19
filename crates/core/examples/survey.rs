// Quick survey: how fast does the hunter find each bug?
use splitbrain_core::{bugs::Bug, hunt::hunt, sim::SimConfig};
fn main() {
    let runs: u64 = std::env::args().nth(1).map(|s| s.parse().unwrap()).unwrap_or(5000);
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    for bug in Bug::ALL {
        let r = hunt(&SimConfig { seed: 1, bug, ..Default::default() }, runs, threads, false, &|_| {});
        println!("{:<24} found={} seed={:?} runs={} search={}ms shrink {}→{} faults ({} runs, {}ms) by={:?}\n    {}",
            bug.id(), r.found, r.seed, r.runs, r.search_ms, r.original_faults.len(), r.minimized_faults.len(), r.shrink_runs, r.shrink_ms, r.caught_by, r.summary.chars().take(220).collect::<String>());
    }
}
