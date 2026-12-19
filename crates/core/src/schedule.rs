//! Fault schedules: the "nemesis" that attacks the cluster.
//!
//! A schedule is a plain list of timed faults. It's generated from the seed,
//! but once generated it is just data: the hunter shrinks it by deleting
//! faults, and the web lab edits it when you click "crash node 3" at some
//! moment. Because the simulator is deterministic, re-running an edited
//! schedule replays everything before the edit exactly.

use crate::rng::Rng;
use serde::{Deserialize, Serialize};

/// Time in microseconds of simulated time.
pub type Micros = u64;
pub const MS: Micros = 1_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FaultKind {
    /// Split the servers into groups that can't reach each other. Clients
    /// can still reach every server (the worst case for stale reads).
    Partition { groups: Vec<Vec<usize>> },
    /// Cut off whoever is leader right now from everyone else.
    IsolateLeader,
    /// Remove every partition.
    Heal,
    /// Crash one server. Its persistent state (term, vote, log) survives.
    Crash { node: usize },
    /// Crash whoever is leader right now.
    CrashLeader,
    /// Restart one crashed server (no-op if it's up).
    Restart { node: usize },
    /// Restart every crashed server.
    RestartAll,
    /// Make one server's timers run at `percent`% of normal speed. A slow
    /// clock means late election timeouts; a fast one means eager elections.
    ClockSkew { node: usize, percent: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    /// When the fault strikes, in microseconds of simulated time.
    pub at: Micros,
    #[serde(flatten)]
    pub kind: FaultKind,
}

impl FaultKind {
    pub fn describe(&self) -> String {
        match self {
            FaultKind::Partition { groups } => {
                let gs: Vec<String> = groups
                    .iter()
                    .map(|g| g.iter().map(|n| format!("n{n}")).collect::<Vec<_>>().join(" "))
                    .collect();
                format!("partition [{}]", gs.join(" | "))
            }
            FaultKind::IsolateLeader => "isolate the leader".into(),
            FaultKind::Heal => "heal the network".into(),
            FaultKind::Crash { node } => format!("crash n{node}"),
            FaultKind::CrashLeader => "crash the leader".into(),
            FaultKind::Restart { node } => format!("restart n{node}"),
            FaultKind::RestartAll => "restart all crashed nodes".into(),
            FaultKind::ClockSkew { node, percent } => format!("n{node} clock at {percent}%"),
        }
    }
}

/// How hard to attack. `faults_per_sec` is the average rate of faults.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct NemesisConfig {
    pub faults_per_sec: f64,
}

impl Default for NemesisConfig {
    fn default() -> Self {
        NemesisConfig { faults_per_sec: 1.6 }
    }
}

/// Generate a schedule for one run. The cluster always gets a quiet tail:
/// at `heal_at` everything is healed and restarted so outstanding client
/// operations can finish and the history is as complete as possible.
pub fn generate(seed: u64, nodes: usize, heal_at: Micros, cfg: NemesisConfig) -> Vec<Fault> {
    let mut rng = Rng::stream(seed, 0xFA17);
    let mut faults = Vec::new();
    let mean_gap = (1_000_000.0 / cfg.faults_per_sec.max(0.01)) as u64;
    let mut t = rng.range(200 * MS, 800 * MS);
    while t < heal_at {
        let roll = rng.range(0, 99);
        let kind = match roll {
            0..=21 => FaultKind::Partition { groups: random_split(&mut rng, nodes) },
            22..=37 => FaultKind::IsolateLeader,
            38..=55 => FaultKind::Heal,
            56..=65 => FaultKind::CrashLeader,
            66..=73 => FaultKind::Crash { node: rng.range(0, nodes as u64 - 1) as usize },
            74..=91 => {
                if rng.chance(0.5) {
                    FaultKind::RestartAll
                } else {
                    FaultKind::Restart { node: rng.range(0, nodes as u64 - 1) as usize }
                }
            }
            _ => FaultKind::ClockSkew {
                node: rng.range(0, nodes as u64 - 1) as usize,
                percent: *rng.pick(&[25, 50, 200, 300, 100]),
            },
        };
        faults.push(Fault { at: t, kind });
        t += rng.range(mean_gap / 4, mean_gap * 7 / 4);
    }
    faults.push(Fault { at: heal_at, kind: FaultKind::Heal });
    faults.push(Fault { at: heal_at, kind: FaultKind::RestartAll });
    faults
}

/// Split `nodes` servers into two (sometimes three) non-empty groups.
fn random_split(rng: &mut Rng, nodes: usize) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..nodes).collect();
    for i in (1..order.len()).rev() {
        let j = rng.range(0, i as u64) as usize;
        order.swap(i, j);
    }
    let three = nodes >= 5 && rng.chance(0.25);
    let mut groups = if three {
        let a = rng.range(1, nodes as u64 - 2) as usize;
        let b = rng.range(a as u64 + 1, nodes as u64 - 1) as usize;
        vec![order[..a].to_vec(), order[a..b].to_vec(), order[b..].to_vec()]
    } else {
        let cut = rng.range(1, nodes as u64 - 1) as usize;
        vec![order[..cut].to_vec(), order[cut..].to_vec()]
    };
    for g in &mut groups {
        g.sort_unstable();
    }
    groups.sort();
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic() {
        assert_eq!(generate(9, 5, 5_000 * MS, NemesisConfig::default()), generate(9, 5, 5_000 * MS, NemesisConfig::default()));
    }

    #[test]
    fn ends_healed_and_sorted() {
        let f = generate(3, 5, 5_000 * MS, NemesisConfig::default());
        assert!(f.windows(2).all(|w| w[0].at <= w[1].at));
        let n = f.len();
        assert_eq!(f[n - 2].kind, FaultKind::Heal);
        assert_eq!(f[n - 1].kind, FaultKind::RestartAll);
    }

    #[test]
    fn partitions_cover_every_node_once() {
        let mut rng = Rng::new(1);
        for _ in 0..200 {
            let g = random_split(&mut rng, 5);
            let mut all: Vec<usize> = g.concat();
            all.sort();
            assert_eq!(all, vec![0, 1, 2, 3, 4]);
            assert!(g.iter().all(|x| !x.is_empty()));
        }
    }
}
