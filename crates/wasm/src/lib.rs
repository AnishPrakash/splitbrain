//! The Splitbrain core compiled to WebAssembly, with a tiny hand-rolled
//! JSON-over-memory interface (no wasm-bindgen, no JS toolchain).
//!
//! The browser:
//!   1. calls `sb_alloc(len)` and copies a UTF-8 JSON request into it,
//!   2. calls `sb_call(op, ptr, len)`, which returns the reply's length,
//!   3. reads the reply from `sb_result_ptr()`.
//!
//! Ops: 0 = bug catalogue, 1 = run one config (returns a trace),
//! 2 = test a batch of seeds (returns the first failing one),
//! 3 = shrink a failing seed and record its trace (returns a hunt report).
//!
//! The hunt is split into batches because the browser has one thread here:
//! JavaScript calls op 2 repeatedly and yields between calls so the page
//! can draw the progress counter.

use serde::Deserialize;
use splitbrain_core::bugs::Bug;
use splitbrain_core::hunt::{shrink, HuntReport};
use splitbrain_core::sim::{run, RunOptions, SimConfig};
use std::cell::RefCell;

thread_local! {
    static RESULT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[no_mangle]
pub extern "C" fn sb_alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len);
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// # Safety
/// `ptr` must come from `sb_alloc(len)` and not be freed twice.
#[no_mangle]
pub unsafe extern "C" fn sb_free(ptr: *mut u8, len: usize) {
    drop(Vec::from_raw_parts(ptr, 0, len));
}

#[no_mangle]
pub extern "C" fn sb_result_ptr() -> *const u8 {
    RESULT.with(|r| r.borrow().as_ptr())
}

/// # Safety
/// `ptr..ptr+len` must be a readable buffer written by the caller.
#[no_mangle]
pub unsafe extern "C" fn sb_call(op: u32, ptr: *const u8, len: usize) -> usize {
    let input = std::str::from_utf8(std::slice::from_raw_parts(ptr, len)).unwrap_or("");
    let out = match dispatch(op, input) {
        Ok(s) => s,
        Err(e) => serde_json::json!({ "error": e }).to_string(),
    };
    RESULT.with(|r| {
        *r.borrow_mut() = out.into_bytes();
        r.borrow().len()
    })
}

#[derive(Deserialize)]
struct Batch {
    config: SimConfig,
    from: u64,
    count: u64,
}

#[derive(Deserialize)]
struct Finish {
    config: SimConfig,
    seed: u64,
    runs: u64,
    search_ms: u64,
}

fn parse<'a, T: Deserialize<'a>>(s: &'a str) -> Result<T, String> {
    serde_json::from_str(s).map_err(|e| format!("bad request: {e}"))
}

fn dispatch(op: u32, input: &str) -> Result<String, String> {
    match op {
        0 => {
            let bugs: Vec<_> = Bug::ALL
                .iter()
                .map(|b| serde_json::json!({ "id": b.id(), "title": b.title(), "explanation": b.explanation(), "caught_by": b.caught_by(), "suggested_nodes": b.suggested_nodes() }))
                .collect();
            Ok(serde_json::Value::from(bugs).to_string())
        }
        1 => {
            let cfg: SimConfig = parse(input)?;
            cfg.validate()?;
            let r = run(&cfg, RunOptions { record: true, stop_on_violation: false });
            serde_json::to_string(&r.trace).map_err(|e| e.to_string())
        }
        2 => {
            let b: Batch = parse(input)?;
            b.config.validate()?;
            for seed in b.from..b.from.saturating_add(b.count.min(10_000)) {
                let cfg = SimConfig { seed, faults: None, ..b.config.clone() };
                if !run(&cfg, RunOptions { record: false, stop_on_violation: true }).verdict.ok {
                    return Ok(serde_json::json!({ "found": seed }).to_string());
                }
            }
            Ok(r#"{"found":null}"#.into())
        }
        3 => {
            let f: Finish = parse(input)?;
            f.config.validate()?;
            let cfg = SimConfig { seed: f.seed, faults: None, ..f.config };
            let original = cfg.schedule();
            let (minimized, shrink_runs) = shrink(&cfg, original.clone());
            let r = run(&SimConfig { faults: Some(minimized.clone()), ..cfg }, RunOptions { record: true, stop_on_violation: false });
            let caught_by = if r.verdict.invariant.is_some() { Some("invariant".to_string()) } else if !r.verdict.linearizability.ok { Some("linearizability".to_string()) } else { None };
            let report = HuntReport {
                found: true,
                seed: Some(f.seed),
                runs: f.runs,
                search_ms: f.search_ms,
                shrink_runs,
                shrink_ms: 0,
                original_faults: original,
                minimized_faults: minimized,
                caught_by,
                summary: r.verdict.summary(),
                trace: r.trace,
            };
            serde_json::to_string(&report).map_err(|e| e.to_string())
        }
        _ => Err(format!("unknown op {op}")),
    }
}
