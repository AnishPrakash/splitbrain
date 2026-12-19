use splitbrain_core::{bugs::Bug, hunt::hunt, sim::SimConfig};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let bug = Bug::parse(&a[1]).unwrap();
    let runs: u64 = a[2].parse().unwrap();
    let nodes: usize = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(5);
    let r = hunt(&SimConfig { seed: 1, bug, nodes, ..Default::default() }, runs, 4, false, &|_| {});
    println!("{} nodes={} found={} seed={:?} runs={} {}ms shrink {}→{} | {}", bug.id(), nodes, r.found, r.seed, r.runs, r.search_ms, r.original_faults.len(), r.minimized_faults.len(), r.summary.chars().take(200).collect::<String>());
}
