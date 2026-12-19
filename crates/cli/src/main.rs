//! `splitbrain`: command-line front end and web server for the Raft lab.
//!
//! ```text
//! splitbrain serve  [--port 7878] [--host 127.0.0.1]   open the web lab
//! splitbrain hunt   <bug> [--runs N] [--nodes N] [--seed S] [--out FILE]
//! splitbrain run    [--bug B] [--seed S] [--nodes N] [--out FILE]
//! splitbrain survey [--runs N]                          hunt every bug, print a table
//! splitbrain soak   [--runs N] [--nodes N]              correct Raft must never fail
//! splitbrain bugs                                       list the bug catalogue
//! ```

mod server;

use splitbrain_core::bugs::Bug;
use splitbrain_core::hunt::hunt;
use splitbrain_core::sim::{run, RunOptions, SimConfig};
use std::collections::HashMap;
use std::process::ExitCode;

const HELP: &str = "splitbrain: a Raft lab that hunts its own bugs

USAGE:
  splitbrain serve  [--port 7878] [--host 127.0.0.1]   start the web lab
  splitbrain hunt   <bug> [--runs N] [--nodes N] [--seed S] [--out FILE]
  splitbrain run    [--bug B] [--seed S] [--nodes N] [--out FILE]
  splitbrain survey [--runs N]                         hunt every bug, print a table
  splitbrain soak   [--runs N] [--nodes N]             run correct Raft, expect zero failures
  splitbrain bugs                                      list the bug catalogue

Bugs: none, double-vote, forget-vote, no-log-freshness-check, no-prev-log-check,
      commit-old-terms, stale-read, early-ack";

/// Minimal argument parser: positional args plus `--flag value` pairs.
struct Args {
    positional: Vec<String>,
    flags: HashMap<String, String>,
}

impl Args {
    fn parse(raw: impl Iterator<Item = String>) -> Result<Args, String> {
        let mut positional = vec![];
        let mut flags = HashMap::new();
        let mut it = raw.peekable();
        while let Some(a) = it.next() {
            if let Some(name) = a.strip_prefix("--") {
                if name == "help" {
                    flags.insert("help".into(), String::new());
                    continue;
                }
                let v = it.next().ok_or_else(|| format!("--{name} needs a value"))?;
                flags.insert(name.to_string(), v);
            } else {
                positional.push(a);
            }
        }
        Ok(Args { positional, flags })
    }

    fn num<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, String> {
        match self.flags.get(name) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| format!("--{name}: \"{v}\" is not a valid number")),
        }
    }

    fn bug(&self, s: &str) -> Result<Bug, String> {
        Bug::parse(s).ok_or_else(|| format!("unknown bug \"{s}\". Run `splitbrain bugs` to list them."))
    }
}

fn threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}\n\nRun `splitbrain --help` for usage.");
            ExitCode::from(2)
        }
    }
}

fn real_main() -> Result<ExitCode, String> {
    let args = Args::parse(std::env::args().skip(1))?;
    let cmd = args.positional.first().map(String::as_str).unwrap_or("help");
    if args.flags.contains_key("help") || cmd == "help" {
        println!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    match cmd {
        "serve" => {
            let port: u16 = args.num("port", 7878)?;
            let host = args.flags.get("host").cloned().unwrap_or_else(|| "127.0.0.1".into());
            server::serve(&host, port)?;
            Ok(ExitCode::SUCCESS)
        }
        "bugs" => {
            for b in Bug::ALL {
                println!("{:<24} {}\n{:<24} {}\n{:<24} caught by: {}\n", b.id(), b.title(), "", b.explanation(), "", b.caught_by());
            }
            Ok(ExitCode::SUCCESS)
        }
        "run" => {
            let bug = args.bug(args.flags.get("bug").map(String::as_str).unwrap_or("none"))?;
            let cfg = SimConfig { seed: args.num("seed", 1)?, bug, nodes: args.num("nodes", 5)?, ..Default::default() };
            cfg.validate()?;
            let out = args.flags.get("out");
            let r = run(&cfg, RunOptions { record: out.is_some(), stop_on_violation: false });
            println!("seed {} · bug {} · {} faults\n{}", cfg.seed, bug.id(), r.faults.len(), r.verdict.summary());
            if let (Some(path), Some(trace)) = (out, r.trace) {
                write_json(path, &trace)?;
            }
            Ok(if r.verdict.ok { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        "hunt" => {
            let name = args.positional.get(1).ok_or("hunt needs a bug name, e.g. `splitbrain hunt stale-read`")?;
            let bug = args.bug(name)?;
            let cfg = SimConfig { seed: args.num("seed", 1)?, bug, nodes: args.num("nodes", bug.suggested_nodes())?, ..Default::default() };
            cfg.validate()?;
            let runs: u64 = args.num("runs", 100_000)?;
            let out = args.flags.get("out");
            println!("Hunting \"{}\" on a {}-node cluster: up to {runs} runs on {} threads...", bug.title(), cfg.nodes, threads());
            let report = hunt(&cfg, runs, threads(), out.is_some(), &|d| {
                if d % 4096 == 0 {
                    eprint!("\r  {d} runs...");
                }
            });
            eprint!("\r");
            if !report.found {
                println!("No failure in {} runs ({} ms).", report.runs, report.search_ms);
                return Ok(ExitCode::SUCCESS);
            }
            println!("FOUND at seed {} after {} runs in {} ms", report.seed.unwrap(), report.runs, report.search_ms);
            println!("Shrunk {} faults to {} in {} re-runs ({} ms):", report.original_faults.len(), report.minimized_faults.len(), report.shrink_runs, report.shrink_ms);
            for f in &report.minimized_faults {
                println!("  {:>8.1} ms  {}", f.at as f64 / 1000.0, f.kind.describe());
            }
            println!("Caught by the {}: {}", report.caught_by.as_deref().unwrap_or("?"), report.summary);
            if let Some(path) = out {
                write_json(path, &report)?;
            }
            Ok(ExitCode::from(1))
        }
        "survey" => {
            let runs: u64 = args.num("runs", 50_000)?;
            println!("{:<24} {:>8} {:>9} {:>10} {:>9}  caught by", "bug", "found", "runs", "search ms", "faults");
            for bug in Bug::ALL {
                let cfg = SimConfig { seed: 1, bug, nodes: bug.suggested_nodes(), ..Default::default() };
                let r = hunt(&cfg, runs, threads(), false, &|_| {});
                let faults = if r.found { format!("{}→{}", r.original_faults.len(), r.minimized_faults.len()) } else { "-".into() };
                println!(
                    "{:<24} {:>8} {:>9} {:>10} {:>9}  {}",
                    bug.id(),
                    if r.found { "yes" } else { "no" },
                    r.runs,
                    r.search_ms,
                    faults,
                    r.caught_by.unwrap_or_else(|| "-".into())
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        "soak" => {
            let runs: u64 = args.num("runs", 20_000)?;
            let cfg = SimConfig { seed: 1, bug: Bug::None, nodes: args.num("nodes", 5)?, ..Default::default() };
            cfg.validate()?;
            let r = hunt(&cfg, runs, threads(), false, &|_| {});
            if r.found {
                println!("FAILURE in correct Raft at seed {}: {}", r.seed.unwrap(), r.summary);
                Ok(ExitCode::from(1))
            } else {
                println!("Correct Raft: {} runs, 0 violations ({} ms).", r.runs, r.search_ms);
                Ok(ExitCode::SUCCESS)
            }
        }
        other => Err(format!("unknown command \"{other}\"")),
    }
}

fn write_json<T: serde::Serialize>(path: &str, v: &T) -> Result<(), String> {
    let json = serde_json::to_string(v).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| format!("can't write {path}: {e}"))?;
    println!("Wrote {path}");
    Ok(())
}
