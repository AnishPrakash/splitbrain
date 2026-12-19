# Splitbrain

**A Raft lab that hunts its own bugs.**

Splitbrain runs a 5-node Raft key-value cluster inside a deterministic simulator and attacks it with partitions, crashes, quick reboots, clock skew, and lost or duplicated messages. Two independent detectors watch every run. When a run goes wrong, Splitbrain shrinks the fault schedule down to the few faults that matter. Then you can scrub through the failure step by step, forwards and backwards, in the browser.

Inject one of seven classic Raft bugs, press **Hunt**, and watch it get found:

| Bug (one-line mutation) | Found at run | Faults: original → minimized | Caught by |
|---|---:|---:|---|
| *none: correct Raft (the control)* | **0 failures in 100,000 runs** | - | - |
| Votes twice in one term | 2 | 17 → 5 | invariant monitor |
| Elects leaders with stale logs | 2 | 17 → 4 | invariant monitor |
| Appends without checking the log matches | 2 | 17 → 4 | invariant monitor |
| Leader serves reads without checking it still leads | 5 | 16 → **1** | history checker *only* |
| Acknowledges writes before replicating them | 2 | 17 → **1** | history checker *only* |
| Commits old-term entries by counting (Figure 8) | **10,113** | 18 → 14 | invariant monitor |
| Forgets its vote after a crash (3 nodes) | **21,655** | 21 → 7 | invariant monitor |

These numbers come from `splitbrain survey --runs 100000` on a 4-core laptop-class VM. Every one of them is reproducible: same seed, same run, bit for bit. The whole survey, including 100,000 runs of correct Raft, takes about 80 seconds.

**Discipline: Endurance.** Splitbrain is one system with five parts, and each part feeds the next: simulator → Raft → detectors → hunter → time-travel UI.

---

## Run it

You need [Rust](https://rustup.rs) (stable). Nothing else: no Node, no database, no build step for the web UI.

```sh
git clone https://github.com/AnishPrakash/splitbrain && cd splitbrain
cargo run --release -- serve
# open http://127.0.0.1:7878
```

Or with Docker:

```sh
docker build -t splitbrain . && docker run --rm -p 7878:7878 splitbrain
```

Or without installing anything, try the **live version**: <https://anishprakash.github.io/splitbrain/>. It runs the same Rust core compiled to WebAssembly in your browser, with one Web Worker per core.

### The 60-second tour

1. Pick **"Leader serves reads without checking it still leads"** and press **Hunt**. It's found in a few runs, and the schedule shrinks to a single fault: *isolate the leader*.
2. The run plays in slow motion. The old leader (★, cut off by red dashed links) keeps answering reads while a new leader takes writes on the other side.
3. In the **client history**, the red bar is the read that no correct ordering of operations can explain. Hover over it.
4. Press **"Same faults, correct Raft"**. The identical schedule passes, so the bug is the cause and the faults alone don't break correct Raft.
5. Now pick **Figure 8** and hunt. You'll watch the counter climb through about 10,000 runs before it finds the one interleaving that breaks it.
6. Pause anywhere, click a node, and **crash it at that exact moment**. The run replays with your fault added. Everything before that moment is identical, because the simulator is deterministic.

Keys: `space` play/pause, `←/→` step one event (`shift` for 20), `j` jump to the violation.

### Command line

```text
splitbrain hunt <bug> [--runs N] [--nodes N] [--seed S] [--out report.json]
splitbrain run  [--bug B] [--seed S] [--nodes N] [--out trace.json]
splitbrain survey [--runs N]        # hunt every bug, print the table above
splitbrain soak   [--runs N]        # correct Raft, expect zero failures
splitbrain bugs                     # the catalogue, with explanations
```

```text
$ cargo run --release -- hunt commit-old-terms
Hunting "Commits old-term entries by counting (Figure 8)" on a 5-node cluster: up to 100000 runs on 4 threads...
FOUND at seed 10113 after 10113 runs in 6843 ms
Shrunk 18 faults to 14 in 33 re-runs (83 ms):
     425.9 ms  crash the leader
     468.0 ms  restart all crashed nodes
     ...
Caught by the invariant: State Machine Safety violated at 6245.5 ms: n3 applied [c1#30 get(x)] at index 103 (term 8), but n1 applied [c0#36 get(x)] (term 9) at the same index
```

Exit codes: `0` = no violation, `1` = violation found, `2` = bad arguments. Bad input gets an error message, not a panic: unknown flags, out-of-range node counts, malformed JSON to the API, and nodes that don't exist in a fault schedule are all rejected.

---

## How it works

```text
 seed ──► nemesis (schedule.rs) ──► fault list ─────────────┐
                                                            ▼
 SimConfig ─────────────────────────────────────►  simulator (sim.rs)
                                                  virtual clock + one ordered event queue
                                                  network: delay / drop / duplicate / partition
                                                            │  drives
                                                            ▼
                                                  Raft nodes × N (raft.rs)  ◄── bug flags (bugs.rs)
                                                  pure state machines, no clock, no I/O
                                                            │
             ┌──────────────────────────────────────────────┼─────────────────────────────┐
             ▼                                              ▼                             ▼
 invariant monitor (invariants.rs)          client history (history.rs)          flight recorder (trace.rs)
 god's-eye view, every step:                what clients asked & were told        steps + message flights
 Election Safety, State Machine Safety              │                                     │
             │                                      ▼                                     ▼
             │                          linearizability checker (checker.rs)     web lab (web/*.js)
             └──────────────► verdict ◄─┘                                         time travel, history chart
                                 │
                                 ▼
                         hunter (hunt.rs): parallel seed search → delta-debugging shrink → re-record
```

| Component | File | What it does |
|---|---|---|
| Deterministic RNG | `crates/core/src/rng.rs` | xoshiro256** seeded by SplitMix64, with separate streams per purpose |
| Raft node | `crates/core/src/raft.rs` | Elections, log replication, commit, client sessions. `step(input) -> outputs`, nothing else |
| Bug catalogue | `crates/core/src/bugs.rs` | Seven mutations. Each one is a single `BUG:`-marked line in `raft.rs` |
| Key-value state machine | `crates/core/src/kv.rs` | get / put / append, with at-most-once client sessions |
| Nemesis | `crates/core/src/schedule.rs` | Generates a timed fault list from a seed |
| Simulator | `crates/core/src/sim.rs` | Virtual time, network, clients with retries and timeouts, crash/restart with durable state |
| Invariant monitor | `crates/core/src/invariants.rs` | Flags the exact step Election Safety or State Machine Safety breaks |
| Linearizability checker | `crates/core/src/checker.rs` | Wing–Gong–Lowe search with memoization, per key |
| Hunter | `crates/core/src/hunt.rs` | Multithreaded seed search, deterministic result, delta-debugging shrinker |
| CLI + HTTP server | `crates/cli/src/` | `hunt`, `run`, `survey`, `soak`, `serve` (web assets compiled into the binary) |
| WebAssembly build | `crates/wasm/src/lib.rs` | The same core for the browser, through a 4-function JSON-over-memory interface |
| Web lab | `web/` | Plain HTML/CSS/JS: SVG cluster, canvas log strips and timeline, SVG history chart |

## Design decisions

**Raft nodes are pure state machines.** A node gets an input (a message or a timer firing) and returns outputs (messages to send, timers to reset, entries applied). It never reads a clock, opens a socket or draws a random number. That one constraint makes everything else possible: the simulator controls every source of nondeterminism, so a run is a pure function of `(seed, bug, fault schedule)`. FoundationDB and TigerBeetle test their production systems this way (deterministic simulation testing).

**One event queue, ordered by `(time, sequence)`.** Ties break by insertion order, never by hash order or thread timing. Faults are inserted before anything else, so adding a fault at time *T* can't reorder any event before *T*. A test checks this property directly: `editing_the_schedule_keeps_the_prefix`. It is what makes click-to-crash in the UI honest: the replay up to your click is provably the same run.

**Separate random streams for the network, timers, clients and the nemesis.** If one stream fed everything, removing a fault would shift every later random draw and the run would change shape completely. With separate streams, the shrinker's edits stay local.

**Two detectors, because they catch different bugs.** The invariant monitor sees all nodes at once and catches protocol bugs at the exact step they happen. But two of the seven bugs (stale reads and early acknowledgements) never violate a Raft invariant: every log is consistent and every node agrees. Only a client can see the lie, so the second detector looks only at what clients saw. It knows nothing about Raft, just like a real user of the database.

**The linearizability checker** asks whether there is any order of operations that respects real time and explains every answer. It uses Wing & Gong's backtracking search with Lowe's memoization of `(operations linearized, model state)`, the same core approach as Porcupine and Knossos. It checks each key separately, which is exact because linearizability is a local property. Operations whose client gave up are allowed to take effect at any point after they were sent, or never. Treating them as failed would produce false alarms, and treating them as succeeded would hide lost writes. Values are unique strings and `append` concatenates, so lost, duplicated or reordered writes show up as an impossible string.

**The hunter's answer doesn't depend on thread scheduling.** Worker threads claim seeds from a shared counter and record the smallest failing seed. A seed is skipped only if it's above the current best, so every seed below the reported one was tested. Run it on 1 core or 64 and you get the same seed. The browser version reaches the same answer by handing out seed batches in order to Web Workers.

**Shrinking is delta debugging over the fault list.** Delete one fault and re-run. Keep the deletion if the run still fails *the same way* (same detector, same property), so the shrinker can't wander off to a different bug. Repeat until no single deletion keeps it failing. Some bugs shrink to one fault ("isolate the leader") and some fail with no faults at all ("votes twice" only needs a split vote).

**Realism where it matters for safety.** State changes are written to disk before a node replies (modelled as synchronous `fsync`), and a crash keeps that state while losing everything in memory. Clients retry with the same sequence number, and the state machine deduplicates, so a retry can't apply an append twice. Candidates resend vote requests, because messages get lost. Leaders append a no-op at the start of their term (Raft §8). The Figure 8 mutation removes it too, because with the no-op in place the counting mistake is almost always masked. That's interesting in itself: the bug only shows when you take away two safeguards.

**Small, reviewable traces.** A trace step carries only the nodes it changed, and only a log that changed, run-length encoded by term. The browser rebuilds the full state at every step in one forward pass, so seeking backwards is an array lookup. A 10-second run with about 4,000 events is about 1.5 MB of JSON.

**No unnecessary dependencies.** The core depends only on `serde` and `serde_json`. The RNG is hand-written because `rand` doesn't promise stable algorithms across versions, and a dependency bump must never silently change every replay. The server is `tiny_http`, the web UI has no framework and no build step, and the WebAssembly build doesn't use `wasm-bindgen`.

## Testing

```sh
cargo test --release --workspace   # ~20 s
```

- **Unit tests:** RNG stability, Raft rules (one vote per term, the log freshness check, prev-entry rejection, stale appends never truncate), session deduplication, schedule generation, invariant detection, and ten checker cases (stale read, lost write, duplicated append, a timed-out write that may or may not have happened, a timed-out write that can't flicker, independent keys, 180 concurrent operations).
- **Determinism tests:** the same config gives a byte-identical trace, and editing the schedule keeps the prefix.
- **End-to-end tests** (`crates/core/tests/catalogue.rs`): correct Raft survives 2,000 adversarial runs on 3 and 5 nodes. Every bug is found by the detector we claim catches it. The minimized schedule then *passes* on correct Raft, which proves each failure is caused by the bug.
- `splitbrain soak --runs 100000` is the long version of the control.

## Limits (on purpose)

- There's no log compaction or snapshotting, and no cluster membership changes. Those are big subsystems of their own, and the brief says four finished parts beat ten half-built ones.
- The disk is modelled as reliable and synchronous. Partial writes and lost fsyncs would be a good next nemesis.
- The network is simulated, so this finds protocol bugs, not bugs in a real network stack.
- The linearizability check has a search budget. If it runs out, the verdict says so instead of claiming a pass. It hasn't happened in any run of the default workload.

## How AI tools were used

Built with Claude (Anthropic's AI assistant) during the contest window, from Fri 18 Dec 18:00 UTC to Mon 21 Dec 18:00 UTC. I chose the lane, the project and the scope, and directed the design: deterministic simulation, two independent detectors, shrinking, and time travel in the browser. Claude wrote the code to that design. I ran the hunts, reviewed the results, and studied the code module by module until I could explain every part. [`STUDY.md`](STUDY.md) is the reading path I used. The commit history shows the build.
