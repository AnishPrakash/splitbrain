//! The deterministic simulator: owns time, the network, the nemesis and the
//! clients, and drives the Raft nodes.
//!
//! Time is virtual. Pending work lives in one ordered queue of
//! `(time, sequence number) -> Event`. The loop pops the earliest event,
//! hands it to whoever it's for, and pushes whatever that produces. Nothing
//! runs concurrently and nothing reads the wall clock, so a run is a pure
//! function of its config (seed + bug + fault schedule). Ten simulated
//! seconds of a 5-node cluster take a few milliseconds of real time, which is
//! what makes hunting through thousands of runs practical.

use crate::bugs::Bug;
use crate::checker;
use crate::history::HistOp;
use crate::invariants::Monitor;
use crate::kv::{ClientId, KvOp};
use crate::raft::{Addr, ClientOutcome, Input, Message, Node, NodeId, Output, Persistent, Role};
use crate::rng::Rng;
use crate::schedule::{self, Fault, FaultKind, Micros, NemesisConfig, MS};
use crate::trace::{rle_terms, MsgFlight, NodeView, Step, Trace};
use crate::verdict::{Stats, Verdict};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const ELECTION_MIN: Micros = 150 * MS;
const ELECTION_MAX: Micros = 300 * MS;
const HEARTBEAT: Micros = 50 * MS;
const CLIENT_TIMEOUT: Micros = 250 * MS;
const CLIENT_RETRY_BACKOFF: Micros = 10 * MS;
const OP_DEADLINE: Micros = 1_500 * MS;
const CHECKER_BUDGET: u64 = 3_000_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetConfig {
    pub min_delay_us: Micros,
    pub max_delay_us: Micros,
    /// Probability a message is silently lost.
    pub drop_rate: f64,
    /// Probability a message is delivered twice.
    pub dup_rate: f64,
}

impl Default for NetConfig {
    fn default() -> Self {
        NetConfig { min_delay_us: MS, max_delay_us: 25 * MS, drop_rate: 0.03, dup_rate: 0.02 }
    }
}

/// Everything that determines a run. `#[serde(default)]` lets API callers
/// send only the fields they care about (e.g. `{"seed": 7, "bug": "stale-read"}`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SimConfig {
    pub seed: u64,
    pub bug: Bug,
    pub nodes: usize,
    pub clients: usize,
    pub keys: u8,
    pub duration_ms: u64,
    pub net: NetConfig,
    pub nemesis: NemesisConfig,
    /// The fault schedule. `None` generates one from the seed.
    pub faults: Option<Vec<Fault>>,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            seed: 1,
            bug: Bug::None,
            nodes: 5,
            clients: 3,
            keys: 2,
            duration_ms: 10_000,
            net: NetConfig::default(),
            nemesis: NemesisConfig::default(),
            faults: None,
        }
    }
}

impl SimConfig {
    /// Validate user input (from the CLI or the web API) so a bad request
    /// gets an error message instead of a panic.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=9).contains(&self.nodes) {
            return Err("nodes must be between 1 and 9".into());
        }
        if !(1..=8).contains(&self.clients) {
            return Err("clients must be between 1 and 8".into());
        }
        if !(1..=6).contains(&self.keys) {
            return Err("keys must be between 1 and 6".into());
        }
        if !(1_000..=60_000).contains(&self.duration_ms) {
            return Err("duration_ms must be between 1000 and 60000".into());
        }
        let n = &self.net;
        if n.min_delay_us > n.max_delay_us || n.max_delay_us > 1_000 * MS {
            return Err("network delays must satisfy min <= max <= 1s".into());
        }
        if !(0.0..=0.5).contains(&n.drop_rate) || !(0.0..=0.5).contains(&n.dup_rate) {
            return Err("drop_rate and dup_rate must be between 0 and 0.5".into());
        }
        if !(0.0..=20.0).contains(&self.nemesis.faults_per_sec) {
            return Err("faults_per_sec must be between 0 and 20".into());
        }
        if let Some(faults) = &self.faults {
            if faults.len() > 10_000 {
                return Err("too many faults".into());
            }
            for f in faults {
                let bad_node = |x: usize| x >= self.nodes;
                let bad = match &f.kind {
                    FaultKind::Crash { node } | FaultKind::Restart { node } => bad_node(*node),
                    FaultKind::ClockSkew { node, percent } => bad_node(*node) || !(10..=1000).contains(percent),
                    FaultKind::Partition { groups } => groups.iter().flatten().any(|&x| bad_node(x)),
                    _ => false,
                };
                if bad {
                    return Err(format!("fault \"{}\" names a node or value out of range", f.kind.describe()));
                }
            }
        }
        Ok(())
    }

    pub fn heal_at(&self) -> Micros {
        (self.duration_ms * MS).saturating_sub(3_000 * MS).max(500 * MS)
    }

    /// The schedule this config will run: the explicit one, or the seed's.
    pub fn schedule(&self) -> Vec<Fault> {
        let mut f = match &self.faults {
            Some(f) => f.clone(),
            None => schedule::generate(self.seed, self.nodes, self.heal_at(), self.nemesis),
        };
        f.sort_by_key(|x| x.at); // stable: equal times keep their order
        f
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RunOptions {
    /// Record a full trace for the web lab (slower, more memory).
    pub record: bool,
    /// Stop as soon as an invariant breaks (the hunter only needs a yes/no).
    pub stop_on_violation: bool,
}

pub struct RunResult {
    pub verdict: Verdict,
    pub faults: Vec<Fault>,
    pub trace: Option<Trace>,
}

enum Event {
    Deliver { flight: usize, from: Addr, to: Addr, msg: Message },
    Election { node: NodeId, gen: u64 },
    Heartbeat { node: NodeId, gen: u64 },
    ClientWake { client: ClientId, gen: u64 },
    Fault(usize),
}

struct InFlightOp {
    seq: u64,
    op: KvOp,
    hist: usize,
    deadline: Micros,
    /// True while we wait for a reply (a wake-up then means "timed out").
    awaiting_reply: bool,
}

struct ClientState {
    seq: u64,
    guess: NodeId,
    gen: u64,
    cur: Option<InFlightOp>,
}

struct Recorder {
    steps: Vec<Step>,
    msgs: Vec<MsgFlight>,
    last_logs: Vec<Vec<[u64; 2]>>,
}

pub struct Sim {
    cfg: SimConfig,
    faults: Vec<Fault>,
    now: Micros,
    seq: u64,
    queue: BTreeMap<(Micros, u64), Event>,
    nodes: Vec<Option<Node>>,
    disks: Vec<Persistent>,
    election_gen: Vec<u64>,
    heartbeat_gen: Vec<u64>,
    clock_pct: Vec<u32>,
    group: Vec<usize>,
    clients: Vec<ClientState>,
    net_rng: Rng,
    timer_rng: Rng,
    client_rng: Rng,
    history: Vec<HistOp>,
    monitor: Monitor,
    stats: Stats,
    rec: Option<Recorder>,
    // Per-event scratch, used to build the trace step.
    touched: Vec<NodeId>,
    notes: Vec<String>,
    partition_changed: bool,
    stop_issuing_at: Micros,
}

impl Sim {
    pub fn new(cfg: SimConfig, opts: RunOptions) -> Self {
        let n = cfg.nodes;
        let faults = cfg.schedule();
        let mut sim = Sim {
            faults: faults.clone(),
            now: 0,
            seq: 0,
            queue: BTreeMap::new(),
            nodes: (0..n).map(|i| Some(Node::new(i, n, cfg.bug))).collect(),
            disks: vec![Persistent::default(); n],
            election_gen: vec![0; n],
            heartbeat_gen: vec![0; n],
            clock_pct: vec![100; n],
            group: vec![0; n],
            clients: (0..cfg.clients).map(|c| ClientState { seq: 0, guess: c % n, gen: 0, cur: None }).collect(),
            net_rng: Rng::stream(cfg.seed, 1),
            timer_rng: Rng::stream(cfg.seed, 2),
            client_rng: Rng::stream(cfg.seed, 3),
            history: Vec::new(),
            monitor: Monitor::default(),
            stats: Stats { events: 0, messages: 0, ops_ok: 0, ops_timed_out: 0, elections: 0, max_term: 0, sim_ms: cfg.duration_ms },
            rec: opts.record.then(|| Recorder { steps: vec![], msgs: vec![], last_logs: vec![vec![]; n] }),
            touched: vec![],
            notes: vec![],
            partition_changed: false,
            stop_issuing_at: (cfg.duration_ms * MS).saturating_sub(1_200 * MS),
            cfg,
        };
        // Faults go in first, so at equal times a fault precedes everything
        // else, and adding a fault never reorders the events before it.
        for (i, f) in faults.iter().enumerate() {
            sim.push(f.at, Event::Fault(i));
        }
        for i in 0..n {
            let out = sim.nodes[i].as_mut().unwrap().start();
            sim.handle_outputs(i, out);
        }
        for c in 0..sim.cfg.clients {
            let start = 300 * MS + sim.client_rng.range(0, 50 * MS);
            sim.push(start, Event::ClientWake { client: c, gen: 0 });
        }
        if let Some(rec) = &mut sim.rec {
            let views = (0..n).map(|i| node_view(&sim.nodes, &sim.disks, &sim.clock_pct, i, &mut rec.last_logs)).collect();
            rec.steps.push(Step {
                t: 0,
                kind: "start".into(),
                actor: None,
                text: format!("{} nodes boot as followers; {} clients wait", n, sim.cfg.clients),
                msg: None,
                views,
                partition: Some(sim.group.clone()),
            });
        }
        sim
    }

    fn push(&mut self, at: Micros, ev: Event) {
        self.seq += 1;
        self.queue.insert((at, self.seq), ev);
    }

    fn step_index(&self) -> usize {
        match &self.rec {
            Some(r) => r.steps.len(),
            None => self.stats.events as usize,
        }
    }

    pub fn run(mut self, opts: RunOptions) -> RunResult {
        let end = self.cfg.duration_ms * MS;
        while let Some((&(at, _), _)) = self.queue.first_key_value() {
            if at > end {
                break;
            }
            let ((at, _), ev) = self.queue.pop_first().unwrap();
            self.now = at;
            self.process(ev);
            if opts.stop_on_violation && self.monitor.violation.is_some() {
                break;
            }
        }
        self.finish()
    }

    // ------------------------------------------------------------ dispatch

    fn process(&mut self, ev: Event) {
        let (kind, actor, text, msg): (&str, Option<Addr>, String, Option<usize>) = match ev {
            Event::Deliver { flight, from, to, msg } => {
                let blocked = self.blocked(from, to);
                if let Some(reason) = blocked {
                    self.set_fate(flight, reason);
                    if self.rec.is_none() {
                        return; // nothing happened; not even a step
                    }
                    ("drop", Some(to), format!("{} → {}: {} lost ({reason})", addr(from), addr(to), msg.label()), Some(flight))
                } else {
                    self.set_fate(flight, "delivered");
                    let text = format!("{} → {}: {}", addr(from), addr(to), msg.label());
                    match to {
                        Addr::Node(i) => self.node_input(i, Input::Msg { from, msg }),
                        Addr::Client(c) => self.client_reply(c, msg),
                    }
                    ("deliver", Some(to), text, Some(flight))
                }
            }
            Event::Election { node, gen } => {
                if self.nodes[node].is_none() || gen != self.election_gen[node] {
                    return; // cancelled timer
                }
                self.node_input(node, Input::ElectionTimeout);
                let term = self.nodes[node].as_ref().map(|n| n.p.term).unwrap_or(0);
                ("election-timeout", Some(Addr::Node(node)), format!("n{node} election timeout: runs for term {term}"), None)
            }
            Event::Heartbeat { node, gen } => {
                if self.nodes[node].is_none() || gen != self.heartbeat_gen[node] {
                    return;
                }
                let text = match self.nodes[node].as_ref().map(|n| n.role) {
                    Some(Role::Leader) => format!("n{node} sends heartbeats"),
                    Some(Role::Candidate) => format!("n{node} re-asks for votes"),
                    _ => return,
                };
                self.node_input(node, Input::HeartbeatTimeout);
                ("heartbeat", Some(Addr::Node(node)), text, None)
            }
            Event::ClientWake { client, gen } => {
                if gen != self.clients[client].gen {
                    return;
                }
                match self.client_wake(client) {
                    Some(text) => ("client", Some(Addr::Client(client)), text, None),
                    None => return,
                }
            }
            Event::Fault(i) => {
                let f = self.faults[i].kind.clone();
                let text = self.apply_fault(&f);
                ("fault", None, text, None)
            }
        };
        self.stats.events += 1;
        self.record_step(kind, actor, text, msg);
    }

    fn record_step(&mut self, kind: &str, actor: Option<Addr>, mut text: String, msg: Option<usize>) {
        let touched = std::mem::take(&mut self.touched);
        let notes = std::mem::take(&mut self.notes);
        let partition_changed = std::mem::replace(&mut self.partition_changed, false);
        let Some(rec) = &mut self.rec else { return };
        for n in notes {
            text.push_str(" · ");
            text.push_str(&n);
        }
        let mut ids = touched;
        ids.sort_unstable();
        ids.dedup();
        let views = ids.into_iter().map(|i| node_view(&self.nodes, &self.disks, &self.clock_pct, i, &mut rec.last_logs)).collect();
        rec.steps.push(Step {
            t: self.now,
            kind: kind.into(),
            actor,
            text,
            msg,
            views,
            partition: partition_changed.then(|| self.group.clone()),
        });
    }

    // ------------------------------------------------------------- network

    /// Why a message from `from` to `to` can't be delivered right now, if
    /// it can't.
    fn blocked(&self, from: Addr, to: Addr) -> Option<&'static str> {
        if let Addr::Node(t) = to {
            if self.nodes[t].is_none() {
                return Some("crashed");
            }
        }
        if let (Addr::Node(a), Addr::Node(b)) = (from, to) {
            if self.group[a] != self.group[b] {
                return Some("partitioned");
            }
        }
        None
    }

    fn send(&mut self, from: Addr, to: Addr, msg: Message) {
        self.stats.messages += 1;
        let copies = if self.net_rng.chance(self.cfg.net.dup_rate) { 2 } else { 1 };
        for copy in 0..copies {
            let delay = self.net_rng.range(self.cfg.net.min_delay_us, self.cfg.net.max_delay_us);
            let arrive = self.now + delay;
            let dropped = self.net_rng.chance(self.cfg.net.drop_rate);
            let cut = self.blocked(from, to) == Some("partitioned");
            let flight = self.new_flight(from, to, &msg, arrive, copy > 0);
            if dropped || cut {
                self.set_fate(flight, if cut { "partitioned" } else { "dropped" });
                continue;
            }
            self.push(arrive, Event::Deliver { flight, from, to, msg: msg.clone() });
        }
    }

    fn new_flight(&mut self, from: Addr, to: Addr, msg: &Message, arrive: Micros, duplicate: bool) -> usize {
        let Some(rec) = &mut self.rec else { return usize::MAX };
        let id = rec.msgs.len();
        rec.msgs.push(MsgFlight { id, from, to, kind: msg.kind(), label: msg.label(), sent: self.now, arrive, fate: "in-flight", duplicate });
        id
    }

    fn set_fate(&mut self, flight: usize, fate: &'static str) {
        if let Some(rec) = &mut self.rec {
            if let Some(m) = rec.msgs.get_mut(flight) {
                m.fate = fate;
            }
        }
    }

    // --------------------------------------------------------------- nodes

    fn node_input(&mut self, i: NodeId, input: Input) {
        let Some(node) = self.nodes[i].as_mut() else { return };
        let out = node.step(input);
        self.handle_outputs(i, out);
    }

    fn handle_outputs(&mut self, i: NodeId, out: Vec<Output>) {
        self.touched.push(i);
        if let Some(n) = &self.nodes[i] {
            self.stats.max_term = self.stats.max_term.max(n.p.term);
        }
        for o in out {
            match o {
                Output::Send { to, msg } => self.send(Addr::Node(i), to, msg),
                Output::ResetElectionTimer => {
                    self.election_gen[i] += 1;
                    let d = self.timer_rng.range(ELECTION_MIN, ELECTION_MAX);
                    let at = self.now + self.skewed(i, d);
                    self.push(at, Event::Election { node: i, gen: self.election_gen[i] });
                }
                Output::ResetHeartbeatTimer => {
                    self.heartbeat_gen[i] += 1;
                    let at = self.now + self.skewed(i, HEARTBEAT);
                    self.push(at, Event::Heartbeat { node: i, gen: self.heartbeat_gen[i] });
                }
                Output::Applied { index, term, cmd } => {
                    let step = self.step_index();
                    self.monitor.on_applied(i, index, term, &cmd, self.now, step);
                }
                Output::BecameLeader { term } => {
                    self.stats.elections += 1;
                    let step = self.step_index();
                    self.monitor.on_leader(i, term, self.now, step);
                    self.notes.push(format!("n{i} becomes leader of term {term}"));
                }
            }
        }
    }

    /// A timer of real duration `d` on a node whose clock runs at `pct`%.
    fn skewed(&self, i: NodeId, d: Micros) -> Micros {
        d * 100 / self.clock_pct[i].max(1) as u64
    }

    fn current_leader(&self) -> Option<NodeId> {
        // With partitions there can be several nodes that think they lead;
        // the one with the highest term is the "real" one.
        self.nodes
            .iter()
            .flatten()
            .filter(|n| n.role == Role::Leader)
            .max_by_key(|n| n.p.term)
            .map(|n| n.id)
    }

    // -------------------------------------------------------------- faults

    fn apply_fault(&mut self, f: &FaultKind) -> String {
        let n = self.cfg.nodes;
        match f {
            FaultKind::Partition { groups } => {
                let mut g = vec![usize::MAX; n];
                for (gi, members) in groups.iter().enumerate() {
                    for &m in members {
                        g[m] = gi;
                    }
                }
                // Nodes not listed form their own group together.
                let extra = groups.len();
                for x in g.iter_mut().filter(|x| **x == usize::MAX) {
                    *x = extra;
                }
                self.group = g;
                self.partition_changed = true;
                format!("⚡ {}", f.describe())
            }
            FaultKind::IsolateLeader => match self.current_leader() {
                Some(l) => {
                    self.group = (0..n).map(|i| if i == l { 1 } else { 0 }).collect();
                    self.partition_changed = true;
                    format!("⚡ isolate leader n{l}")
                }
                None => "⚡ isolate the leader (no leader right now)".into(),
            },
            FaultKind::Heal => {
                self.group = vec![0; n];
                self.partition_changed = true;
                "⚡ heal the network".into()
            }
            FaultKind::Crash { node } => self.crash(*node),
            FaultKind::CrashLeader => match self.current_leader() {
                Some(l) => self.crash(l),
                None => "⚡ crash the leader (no leader right now)".into(),
            },
            FaultKind::Restart { node } => self.restart(*node),
            FaultKind::RestartAll => {
                let down: Vec<NodeId> = (0..n).filter(|&i| self.nodes[i].is_none()).collect();
                for &i in &down {
                    self.restart(i);
                }
                if down.is_empty() {
                    "⚡ restart all (none down)".into()
                } else {
                    format!("⚡ restart {}", down.iter().map(|i| format!("n{i}")).collect::<Vec<_>>().join(", "))
                }
            }
            FaultKind::ClockSkew { node, percent } => {
                self.clock_pct[*node] = *percent;
                self.touched.push(*node);
                format!("⚡ n{node} clock now runs at {percent}%")
            }
        }
    }

    fn crash(&mut self, i: NodeId) -> String {
        self.touched.push(i);
        match self.nodes[i].take() {
            Some(node) => {
                self.disks[i] = node.p; // persistent state survives on "disk"
                self.election_gen[i] += 1;
                self.heartbeat_gen[i] += 1;
                format!("⚡ crash n{i}")
            }
            None => format!("⚡ crash n{i} (already down)"),
        }
    }

    fn restart(&mut self, i: NodeId) -> String {
        if self.nodes[i].is_some() {
            return format!("⚡ restart n{i} (already up)");
        }
        let disk = std::mem::take(&mut self.disks[i]);
        let mut node = Node::restore(i, self.cfg.nodes, self.cfg.bug, disk);
        let out = node.start();
        self.nodes[i] = Some(node);
        self.handle_outputs(i, out);
        format!("⚡ restart n{i}")
    }

    // ------------------------------------------------------------- clients

    fn client_token(c: ClientId, seq: u64) -> String {
        format!("{}{}", (b'A' + (c as u8 % 26)) as char, seq)
    }

    fn client_send(&mut self, c: ClientId) {
        let (seq, op, guess) = {
            let st = &self.clients[c];
            let cur = st.cur.as_ref().unwrap();
            (cur.seq, cur.op.clone(), st.guess)
        };
        let hist = self.clients[c].cur.as_ref().unwrap().hist;
        self.history[hist].attempts += 1;
        self.send(Addr::Client(c), Addr::Node(guess), Message::ClientRequest { client: c, seq, op });
        let st = &mut self.clients[c];
        st.cur.as_mut().unwrap().awaiting_reply = true;
        st.gen += 1;
        let gen = st.gen;
        self.push(self.now + CLIENT_TIMEOUT, Event::ClientWake { client: c, gen });
    }

    fn schedule_next_op(&mut self, c: ClientId) {
        let think = self.client_rng.range(5 * MS, 60 * MS);
        self.clients[c].gen += 1;
        let gen = self.clients[c].gen;
        self.push(self.now + think, Event::ClientWake { client: c, gen });
    }

    /// A client's timer fired: start a new op, retry, or give up.
    fn client_wake(&mut self, c: ClientId) -> Option<String> {
        let n = self.cfg.nodes;
        match self.clients[c].cur.as_ref().map(|x| (x.awaiting_reply, x.deadline, x.hist)) {
            None => {
                if self.now >= self.stop_issuing_at {
                    return None; // done for this run
                }
                let key = self.client_rng.range(0, self.cfg.keys as u64 - 1) as u8;
                let st = &mut self.clients[c];
                st.seq += 1;
                let seq = st.seq;
                let roll = self.client_rng.range(0, 99);
                let op = if roll < 45 {
                    KvOp::Get { key }
                } else if roll < 62 {
                    KvOp::Put { key, value: Self::client_token(c, seq) }
                } else {
                    KvOp::Append { key, value: Self::client_token(c, seq) }
                };
                let hist = self.history.len();
                self.history.push(HistOp { id: hist, client: c, op: op.clone(), call: self.now, ret: None, result: None, attempts: 0 });
                self.clients[c].cur = Some(InFlightOp { seq, op: op.clone(), hist, deadline: self.now + OP_DEADLINE, awaiting_reply: false });
                self.client_send(c);
                Some(format!("c{c} sends {} to n{}", op.describe(), self.clients[c].guess))
            }
            Some((awaiting, deadline, hist)) => {
                if self.now >= deadline {
                    // Give up. The op stays in the history with no return:
                    // it may or may not have happened.
                    self.clients[c].cur = None;
                    self.stats.ops_timed_out += 1;
                    self.schedule_next_op(c);
                    return Some(format!("c{c} gives up on {} (outcome unknown)", self.history[hist].op.describe()));
                }
                if awaiting {
                    // Timed out waiting: maybe that node is down or cut off.
                    self.clients[c].guess = (self.clients[c].guess + 1) % n;
                }
                self.client_send(c);
                Some(format!("c{c} retries {} at n{}", self.history[hist].op.describe(), self.clients[c].guess))
            }
        }
    }

    fn client_reply(&mut self, c: ClientId, msg: Message) {
        let Message::ClientReply { seq, outcome } = msg else { return };
        let Some(cur) = self.clients[c].cur.as_ref() else { return };
        if cur.seq != seq {
            return; // a late reply to an op we already finished or gave up on
        }
        let hist = cur.hist;
        match outcome {
            ClientOutcome::Ok { value } => {
                let h = &mut self.history[hist];
                h.ret = Some(self.now);
                h.result = Some(if h.op.is_read() { value } else { String::new() });
                self.clients[c].cur = None;
                self.stats.ops_ok += 1;
                self.schedule_next_op(c);
            }
            ClientOutcome::NotLeader { hint } => {
                let st = &mut self.clients[c];
                st.guess = match hint {
                    Some(h) if h != st.guess => h,
                    _ => (st.guess + 1) % self.cfg.nodes,
                };
                st.cur.as_mut().unwrap().awaiting_reply = false;
                st.gen += 1;
                let gen = st.gen;
                self.push(self.now + CLIENT_RETRY_BACKOFF, Event::ClientWake { client: c, gen });
            }
        }
    }

    // ---------------------------------------------------------------- end

    fn finish(mut self) -> RunResult {
        let lin = checker::check(&self.history, CHECKER_BUDGET);
        let invariant = self.monitor.violation.take();
        let ok = invariant.is_none() && lin.ok;
        let verdict = Verdict { ok, invariant, linearizability: lin, stats: self.stats.clone() };
        let trace = self.rec.take().map(|rec| {
            let mut msgs = rec.msgs;
            for m in &mut msgs {
                if m.fate == "in-flight" && m.arrive > self.now {
                    m.fate = "in-flight";
                }
            }
            Trace { config: SimConfig { faults: Some(self.faults.clone()), ..self.cfg.clone() }, steps: rec.steps, msgs, history: self.history.clone(), verdict: verdict.clone(), end: self.now }
        });
        RunResult { verdict, faults: self.faults, trace }
    }
}

fn addr(a: Addr) -> String {
    match a {
        Addr::Node(i) => format!("n{i}"),
        Addr::Client(c) => format!("c{c}"),
    }
}

fn node_view(nodes: &[Option<Node>], disks: &[Persistent], clock: &[u32], i: NodeId, last_logs: &mut [Vec<[u64; 2]>]) -> NodeView {
    match &nodes[i] {
        Some(n) => {
            let rle = rle_terms(n.p.log.iter().map(|e| e.term));
            let log = if rle != last_logs[i] {
                last_logs[i] = rle.clone();
                Some(rle)
            } else {
                None
            };
            NodeView {
                id: i,
                up: true,
                role: n.role,
                term: n.p.term,
                voted_for: n.p.voted_for,
                leader_hint: n.leader_hint,
                commit: n.commit_index,
                applied: n.last_applied,
                log_len: n.last_index(),
                log,
                kv: n.kv.data.values().cloned().collect::<Vec<_>>().into_iter().collect(),
                clock_pct: clock[i],
            }
        }
        None => {
            let d = &disks[i];
            let rle = rle_terms(d.log.iter().map(|e| e.term));
            let log = if rle != last_logs[i] {
                last_logs[i] = rle.clone();
                Some(rle)
            } else {
                None
            };
            NodeView {
                id: i,
                up: false,
                role: Role::Follower,
                term: d.term,
                voted_for: d.voted_for,
                leader_hint: None,
                commit: 0,
                applied: 0,
                log_len: d.log.len() as u64,
                log,
                kv: vec![],
                clock_pct: clock[i],
            }
        }
    }
}

/// Run one simulation.
pub fn run(cfg: &SimConfig, opts: RunOptions) -> RunResult {
    Sim::new(cfg.clone(), opts).run(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_replay() {
        let cfg = SimConfig { seed: 11, ..Default::default() };
        let a = run(&cfg, RunOptions { record: true, ..Default::default() }).trace.unwrap();
        let b = run(&cfg, RunOptions { record: true, ..Default::default() }).trace.unwrap();
        assert_eq!(serde_json::to_string(&a).unwrap(), serde_json::to_string(&b).unwrap());
    }

    #[test]
    fn correct_raft_makes_progress_and_passes() {
        let cfg = SimConfig { seed: 5, ..Default::default() };
        let r = run(&cfg, RunOptions::default());
        assert!(r.verdict.ok, "{}", r.verdict.summary());
        assert!(r.verdict.stats.ops_ok > 50, "only {} ops completed", r.verdict.stats.ops_ok);
    }

    #[test]
    fn quiet_network_elects_one_leader() {
        let cfg = SimConfig { seed: 3, faults: Some(vec![]), net: NetConfig { drop_rate: 0.0, dup_rate: 0.0, ..Default::default() }, ..Default::default() };
        let r = run(&cfg, RunOptions::default());
        assert!(r.verdict.ok);
        assert!(r.verdict.stats.elections >= 1 && r.verdict.stats.elections <= 3);
        assert_eq!(r.verdict.stats.ops_timed_out, 0);
    }

    #[test]
    fn editing_the_schedule_keeps_the_prefix() {
        // Add a crash at 4s to seed 8's schedule: every step before 4s must
        // be identical. This is what makes click-to-inject-fault work.
        let base = SimConfig { seed: 8, ..Default::default() };
        let mut faults = base.schedule();
        let a = run(&SimConfig { faults: Some(faults.clone()), ..base.clone() }, RunOptions { record: true, ..Default::default() }).trace.unwrap();
        faults.push(Fault { at: 4_000 * MS, kind: FaultKind::Crash { node: 0 } });
        let b = run(&SimConfig { faults: Some(faults), ..base }, RunOptions { record: true, ..Default::default() }).trace.unwrap();
        let pa: Vec<String> = a.steps.iter().take_while(|s| s.t < 4_000 * MS).map(|s| format!("{}{}", s.t, s.text)).collect();
        let pb: Vec<String> = b.steps.iter().take_while(|s| s.t < 4_000 * MS).map(|s| format!("{}{}", s.t, s.text)).collect();
        assert!(pa.len() > 100);
        assert_eq!(pa, pb);
    }

    #[test]
    fn rejects_bad_config() {
        assert!(SimConfig { nodes: 0, ..Default::default() }.validate().is_err());
        let bad = SimConfig { faults: Some(vec![Fault { at: 0, kind: FaultKind::Crash { node: 7 } }]), ..Default::default() };
        assert!(bad.validate().is_err());
        assert!(SimConfig::default().validate().is_ok());
    }
}
