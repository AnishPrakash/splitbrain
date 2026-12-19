// Splitbrain web lab.
//
// The server simulates; this file only draws. A trace arrives as a list of
// steps that each carry just the nodes they changed. On load we walk it once
// to rebuild the full cluster state at every step, so seeking to any moment
// (forwards or backwards) is just an array lookup.
'use strict';

const $ = (id) => document.getElementById(id);
const SVGNS = 'http://www.w3.org/2000/svg';
const COLORS = {
  leader: '#ffcc4d', candidate: '#b48cff', follower: '#5b7088', down: '#2a2f36',
  vote: '#b48cff', append: '#5cc8ff', heartbeat: '#4a6684', client: '#6ee7a8', bad: '#ff5d6c',
};
const GROUP_COLORS = ['#5cc8ff', '#ff8f5c', '#6ee7a8', '#e879f9'];

const S = {
  bugs: [], bug: 'stale-read', trace: null,
  states: [], times: [], cur: -1, t: 0, end: 1,
  playing: false, speed: 0.03, lastFrame: 0,
  violationT: null, violationStep: null, culprit: null, failKey: null,
  faultTimes: [], leaderTimes: [], hunting: false,
};

// ---------------------------------------------------------------- helpers

const fmtMs = (us) => `${(us / 1000).toLocaleString(undefined, { minimumFractionDigits: 1, maximumFractionDigits: 1 })} ms`;
const fmtInt = (n) => Number(n).toLocaleString();
const termColor = (term) => (term === 0 ? '#333' : `hsl(${(term * 67) % 360} 65% 58%)`);
const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const addrName = (a) => (a.type === 'Node' ? `n${a.id}` : `c${a.id}`);

function el(tag, attrs = {}, parent) {
  const e = document.createElementNS(SVGNS, tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
  if (parent) parent.appendChild(e);
  return e;
}

/** Index of the last step at or before time t (binary search). */
function stepAt(t) {
  const a = S.times;
  let lo = 0, hi = a.length - 1, ans = 0;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (a[mid] <= t) { ans = mid; lo = mid + 1; } else hi = mid - 1;
  }
  return ans;
}

function setupCanvas(canvas, cssHeight) {
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.clientWidth;
  canvas.width = Math.max(1, Math.floor(w * dpr));
  canvas.height = Math.floor(cssHeight * dpr);
  canvas.style.height = cssHeight + 'px';
  const ctx = canvas.getContext('2d');
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  return { ctx, w, h: cssHeight };
}

// ---------------------------------------------------------------- backend
//
// Two ways to run the simulator, same answers either way:
//  * server: `splitbrain serve` runs it natively on every core.
//  * wasm:   on a static host (GitHub Pages) there is no API, so we load the
//            same Rust core compiled to WebAssembly and hunt with one Web
//            Worker per CPU core.

const backend = { mode: null, wasm: null, workers: [] };

async function initBackend() {
  try {
    const r = await fetch('api/bugs');
    if (r.ok && (r.headers.get('content-type') || '').includes('json')) {
      backend.mode = 'server';
      $('mode').textContent = 'Simulating natively on the server';
      return r.json();
    }
  } catch (_) { /* no server: fall through to WebAssembly */ }
  backend.mode = 'wasm';
  const { instance } = await WebAssembly.instantiate(await (await fetch('splitbrain.wasm')).arrayBuffer(), {});
  backend.wasm = instance.exports;
  const cores = Math.max(1, Math.min(8, navigator.hardwareConcurrency || 2));
  backend.workers = Array.from({ length: cores }, () => new Worker('worker.js'));
  $('mode').textContent = `Simulating in your browser: Rust → WebAssembly, ${cores} workers`;
  return wasmCall(0, {});
}

/** Call the WebAssembly core: JSON in, JSON out, through linear memory. */
function wasmCall(op, obj) {
  const x = backend.wasm;
  const bytes = new TextEncoder().encode(JSON.stringify(obj));
  const p = x.sb_alloc(bytes.length);
  new Uint8Array(x.memory.buffer, p, bytes.length).set(bytes);
  const n = x.sb_call(op, p, bytes.length);
  x.sb_free(p, bytes.length);
  const out = JSON.parse(new TextDecoder().decode(new Uint8Array(x.memory.buffer, x.sb_result_ptr(), n)));
  if (out && out.error) throw new Error(out.error);
  return out;
}

async function api(path, body) {
  const res = await fetch(path, body === undefined ? {} : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
  if (!res.ok) {
    let msg = res.statusText;
    try { msg = (await res.json()).error || msg; } catch (_) { /* not JSON */ }
    throw new Error(msg);
  }
  return res;
}

async function backendRun(cfg) {
  if (backend.mode === 'server') return (await api('api/run', cfg)).json();
  await new Promise((r) => setTimeout(r, 0)); // let the page paint first
  return wasmCall(1, cfg);
}

/** Hunt for the smallest failing seed. `onProgress(runs)` is called as it goes. */
async function backendHunt(config, maxRuns, onProgress) {
  if (backend.mode === 'server') {
    const res = await api('api/hunt', { config, max_runs: maxRuns });
    const reader = res.body.getReader();
    const dec = new TextDecoder();
    let buf = '', report = null;
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += dec.decode(value, { stream: true });
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, nl); buf = buf.slice(nl + 1);
        if (!line.trim()) continue;
        const msg = JSON.parse(line);
        if (msg.type === 'progress') onProgress(msg.runs);
        else if (msg.type === 'result') report = msg.report;
      }
    }
    return report;
  }
  // WebAssembly: hand out batches of seeds, in order, to idle workers. A
  // batch that starts above the best failing seed so far is never sent, and
  // every batch below it finishes, so the result is the smallest failing
  // seed: exactly what the native hunter reports.
  const BATCH = 100, start = config.seed ?? 1, end = start + maxRuns, t0 = performance.now();
  let next = start, best = Infinity, done = 0;
  await new Promise((resolve, reject) => {
    let busy = 0;
    const feed = (w) => {
      if (next >= end || next >= best) { if (busy === 0) resolve(); return; }
      const from = next, count = Math.min(BATCH, end - next);
      next += count; busy++;
      w.onmessage = (e) => {
        busy--;
        if (e.data.error) { reject(new Error(e.data.error)); return; }
        if (e.data.found != null) best = Math.min(best, e.data.found);
        done += e.data.found != null ? e.data.found - from + 1 : count;
        onProgress(done);
        feed(w);
      };
      w.postMessage({ config, from, count });
    };
    backend.workers.forEach(feed);
  });
  const search_ms = Math.round(performance.now() - t0);
  if (best === Infinity) return { found: false, runs: done, search_ms, minimized_faults: [], original_faults: [] };
  await new Promise((r) => setTimeout(r, 0));
  return wasmCall(3, { config, seed: best, runs: best - start + 1, search_ms });
}

function showError(e) {
  const v = $('verdict');
  v.className = 'verdict bad';
  v.innerHTML = `<b>Error</b>${esc(e.message || e)}`;
}

// ---------------------------------------------------------------- bugs

async function loadBugs() {
  S.bugs = await initBackend();
  const list = $('bugList');
  list.innerHTML = '';
  for (const b of S.bugs) {
    const d = document.createElement('div');
    d.className = 'bug';
    d.tabIndex = 0;
    d.setAttribute('role', 'radio');
    d.dataset.id = b.id;
    d.innerHTML = `<div class="t">${esc(b.title)}</div><div class="c">${esc(b.id)} · caught by ${esc(b.caught_by)}</div><div class="x">${esc(b.explanation)}</div>`;
    d.onclick = () => selectBug(b.id);
    d.onkeydown = (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); selectBug(b.id); } };
    list.appendChild(d);
  }
  selectBug(S.bug);
}

function selectBug(id) {
  S.bug = id;
  for (const d of document.querySelectorAll('.bug')) d.setAttribute('aria-checked', String(d.dataset.id === id));
  const b = S.bugs.find((x) => x.id === id);
  if (b) $('nodes').value = String(b.suggested_nodes);
}

// ---------------------------------------------------------------- trace

function loadTrace(trace, keepTime = false) {
  S.trace = trace;
  const n = trace.config.nodes;
  S.states = [];
  S.times = [];
  let nodes = new Array(n).fill(null);
  let part = new Array(n).fill(0);
  S.faultTimes = [];
  S.leaderTimes = [];
  trace.steps.forEach((st) => {
    if (st.views && st.views.length) {
      nodes = nodes.slice();
      for (const v of st.views) {
        const prev = nodes[v.id];
        nodes[v.id] = Object.assign({}, v, { log: v.log || (prev ? prev.log : []) });
      }
    }
    if (st.partition) part = st.partition;
    S.states.push({ nodes, part });
    S.times.push(st.t);
    if (st.kind === 'fault') S.faultTimes.push(st.t);
    if (st.text.includes('becomes leader')) S.leaderTimes.push(st.t);
  });
  S.end = Math.max(trace.end, 1);
  const v = trace.verdict;
  S.violationT = null; S.violationStep = null; S.culprit = null; S.failKey = null;
  if (v.invariant) {
    S.violationT = v.invariant.at;
    S.violationStep = v.invariant.step;
  } else if (!v.linearizability.ok) {
    S.culprit = v.linearizability.culprit;
    S.failKey = v.linearizability.key;
    const op = trace.history.find((h) => h.id === S.culprit);
    S.violationT = op && op.ret != null ? op.ret : null;
  }
  $('jumpBtn').disabled = S.violationT == null;
  $('seed').value = trace.config.seed;
  renderVerdict();
  buildCluster();
  renderHistory();
  S.cur = -1;
  seek(keepTime ? Math.min(S.t, S.end) : 0);
}

function renderVerdict() {
  const v = S.trace.verdict;
  const box = $('verdict');
  const st = v.stats;
  const where = `seed ${S.trace.config.seed} · ${S.trace.config.nodes} nodes · bug: ${S.trace.config.bug}`;
  if (v.invariant) {
    box.className = 'verdict bad';
    box.innerHTML = `<b>${esc(v.invariant.property)} violated</b> at ${fmtMs(v.invariant.at)}: ${esc(v.invariant.detail)}<br><span class="muted">${esc(where)}</span>`;
  } else if (!v.linearizability.ok) {
    box.className = 'verdict bad';
    box.innerHTML = `<b>Not linearizable.</b> ${esc(v.linearizability.explanation)}<br><span class="muted">Raft's own invariants all held. Only the client history shows the lie. ${esc(where)}</span>`;
  } else {
    box.className = 'verdict ok';
    const unk = v.linearizability.unknown ? ' (history check hit its budget)' : '';
    box.innerHTML = `<b>Passed.</b> ${fmtInt(st.ops_ok)} operations answered, ${st.ops_timed_out} timed out, ${st.elections} elections, every invariant held and the history is linearizable${unk}.<br><span class="muted">${esc(where)}</span>`;
  }
}

// ---------------------------------------------------------------- cluster

let geo = null;

function buildCluster() {
  const svg = $('cluster');
  svg.innerHTML = '';
  const n = S.trace.config.nodes, nc = S.trace.config.clients;
  const cx = 320, cy = 200, r = n <= 3 ? 120 : 145;
  const pos = [];
  for (let i = 0; i < n; i++) {
    const a = -Math.PI / 2 + (i * 2 * Math.PI) / n;
    pos.push({ x: cx + r * Math.cos(a), y: cy + r * Math.sin(a) });
  }
  const cpos = [];
  for (let c = 0; c < nc; c++) cpos.push({ x: 320 + (c - (nc - 1) / 2) * 110, y: 425 });
  const links = el('g', {}, svg);
  const linkEls = [];
  for (let i = 0; i < n; i++) for (let j = i + 1; j < n; j++) {
    linkEls.push({ i, j, e: el('line', { x1: pos[i].x, y1: pos[i].y, x2: pos[j].x, y2: pos[j].y, stroke: '#223044', 'stroke-width': 1 }, links) });
  }
  const clientG = el('g', {}, svg);
  cpos.forEach((p, c) => {
    el('rect', { x: p.x - 22, y: p.y - 13, width: 44, height: 26, rx: 6, fill: '#13261d', stroke: '#2f6b4c' }, clientG);
    const t = el('text', { x: p.x, y: p.y + 4, 'text-anchor': 'middle', fill: '#9fe7c1', 'font-size': 12, 'font-weight': 600 }, clientG);
    t.textContent = `c${c}`;
  });
  const msgG = el('g', {}, svg);
  const nodeEls = pos.map((p, i) => {
    const g = el('g', { class: 'node', tabindex: 0, role: 'button', 'aria-label': `node n${i}`, style: 'cursor:pointer' }, svg);
    const halo = el('circle', { cx: p.x, cy: p.y, r: 41, fill: 'none', 'stroke-width': 3, stroke: 'transparent' }, g);
    const body = el('circle', { cx: p.x, cy: p.y, r: 33, fill: COLORS.follower, stroke: '#0b0f14', 'stroke-width': 2 }, g);
    const name = el('text', { x: p.x, y: p.y - 5, 'text-anchor': 'middle', fill: '#0b0f14', 'font-size': 15, 'font-weight': 700 }, g);
    name.textContent = `n${i}`;
    const term = el('text', { x: p.x, y: p.y + 12, 'text-anchor': 'middle', fill: '#0b0f14', 'font-size': 11, 'font-weight': 600 }, g);
    const info = el('text', { x: p.x, y: p.y + 52, 'text-anchor': 'middle', fill: '#7d8da1', 'font-size': 11 }, g);
    const crown = el('text', { x: p.x, y: p.y - 40, 'text-anchor': 'middle', fill: COLORS.leader, 'font-size': 16 }, g);
    const title = el('title', {}, g);
    g.addEventListener('click', (e) => openPopover(i, e.clientX, e.clientY));
    g.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        const b = g.getBoundingClientRect();
        openPopover(i, b.right, b.top);
      }
    });
    return { halo, body, name, term, info, crown, title };
  });
  geo = { pos, cpos, linkEls, nodeEls, msgG };
}

function addrPos(a) {
  return a.type === 'Node' ? geo.pos[a.id] : geo.cpos[a.id];
}

function renderClusterState(state) {
  const { nodes, part } = state;
  const groups = new Set(part).size;
  for (const L of geo.linkEls) {
    const cut = part[L.i] !== part[L.j];
    L.e.setAttribute('stroke', cut ? '#ff5d6c' : '#223044');
    L.e.setAttribute('stroke-dasharray', cut ? '3 5' : '');
    L.e.setAttribute('stroke-opacity', cut ? '0.55' : '1');
  }
  nodes.forEach((v, i) => {
    const E = geo.nodeEls[i];
    if (!v) return;
    const fill = !v.up ? COLORS.down : COLORS[v.role];
    E.body.setAttribute('fill', fill);
    E.body.setAttribute('stroke', S.violationNodes && S.violationNodes.includes(i) && S.t >= S.violationT ? COLORS.bad : '#0b0f14');
    E.name.setAttribute('fill', v.up ? '#0b0f14' : '#7d8da1');
    E.term.setAttribute('fill', v.up ? '#0b0f14' : '#7d8da1');
    E.name.textContent = v.up ? `n${i}` : `n${i} ✕`;
    E.term.textContent = `term ${v.term}`;
    E.crown.textContent = v.up && v.role === 'leader' ? '★' : '';
    E.halo.setAttribute('stroke', groups > 1 ? GROUP_COLORS[part[i] % GROUP_COLORS.length] : 'transparent');
    const clock = v.clock_pct !== 100 ? ` · clock ${v.clock_pct}%` : '';
    E.info.textContent = v.up ? `log ${v.log_len} · commit ${v.commit}${clock}` : `crashed · log ${v.log_len} on disk`;
    const kv = (v.kv || []).map((x, k) => `${'xyzwuv'[k]}="${x}"`).join(' ');
    E.title.textContent = `n${i} · ${v.up ? v.role : 'crashed'} · term ${v.term} · voted for ${v.voted_for == null ? 'nobody' : 'n' + v.voted_for}\ncommit ${v.commit}, applied ${v.applied}, log ${v.log_len}\n${kv}`;
  });
}

function renderMessages() {
  const t = S.t, msgs = S.trace.msgs;
  // Messages are stored in send order; find the window that could be in flight.
  const lookback = (S.trace.config.net.max_delay_us || 25000) + 1000;
  let lo = 0, hi = msgs.length;
  while (lo < hi) { const m = (lo + hi) >> 1; if (msgs[m].sent < t - lookback) lo = m + 1; else hi = m; }
  let out = '';
  for (let k = lo; k < msgs.length && msgs[k].sent <= t; k++) {
    const m = msgs[k];
    if (t >= m.arrive) continue;
    const span = Math.max(1, m.arrive - m.sent);
    const p = (t - m.sent) / span;
    const a = addrPos(m.from), b = addrPos(m.to);
    if (!a || !b) continue;
    const lost = m.fate !== 'delivered' && m.fate !== 'in-flight';
    if (lost && p > 0.55) continue;
    const x = a.x + (b.x - a.x) * p, y = a.y + (b.y - a.y) * p;
    const col = COLORS[m.kind] || '#999';
    if (lost && p > 0.4) {
      out += `<text x="${x}" y="${y + 4}" text-anchor="middle" fill="${COLORS.bad}" font-size="12" font-weight="700">✕</text>`;
    } else {
      const rr = m.kind === 'heartbeat' ? 3 : 4.5;
      out += `<circle cx="${x.toFixed(1)}" cy="${y.toFixed(1)}" r="${rr}" fill="${col}" opacity="${lost ? 0.55 : 0.95}"/>`;
    }
  }
  geo.msgG.innerHTML = out;
}

// ---------------------------------------------------------------- logs

function renderLogs(state) {
  const canvas = $('logs');
  const n = S.trace.config.nodes;
  const rowH = 20, top = 16;
  const { ctx, w } = setupCanvas(canvas, top + n * rowH + 6);
  ctx.clearRect(0, 0, w, top + n * rowH + 6);
  const expanded = state.nodes.map((v) => {
    const terms = [];
    if (v && v.log) for (const [term, count] of v.log) for (let k = 0; k < count; k++) terms.push(term);
    return terms;
  });
  const maxLen = Math.max(1, ...expanded.map((t) => t.length));
  const labelW = 34;
  const cell = Math.max(1, Math.min(9, (w - labelW - 8) / maxLen));
  // Where do logs disagree? Compare terms at each index among all nodes.
  const disagree = new Array(maxLen).fill(false);
  for (let i = 0; i < maxLen; i++) {
    let seen = null;
    for (const t of expanded) {
      if (i >= t.length) continue;
      if (seen === null) seen = t[i];
      else if (seen !== t[i]) { disagree[i] = true; break; }
    }
  }
  ctx.font = '11px ui-monospace, Menlo, monospace';
  ctx.fillStyle = '#ff5d6c';
  for (let i = 0; i < maxLen; i++) if (disagree[i]) ctx.fillText('▲', labelW + i * cell + cell / 2 - 4, 12);
  state.nodes.forEach((v, r) => {
    const y = top + r * rowH;
    ctx.fillStyle = v && v.up ? '#dbe4ee' : '#566273';
    ctx.fillText(`n${r}`, 4, y + 13);
    const terms = expanded[r];
    for (let i = 0; i < terms.length; i++) {
      ctx.fillStyle = termColor(terms[i]);
      ctx.globalAlpha = v && v.up ? (i < (v.commit || 0) ? 1 : 0.55) : 0.3;
      ctx.fillRect(labelW + i * cell, y + 3, Math.max(1, cell - (cell > 3 ? 1 : 0)), rowH - 7);
    }
    ctx.globalAlpha = 1;
    if (v && v.up && v.commit > 0) {
      const x = labelW + v.commit * cell;
      ctx.fillStyle = '#ffffff';
      ctx.fillRect(x - 1, y, 2, rowH - 1);
    }
  });
}

// ---------------------------------------------------------------- events

function renderEvents(i) {
  const steps = S.trace.steps;
  const st = steps[i];
  const vio = S.violationStep === i ? ' <b style="color:var(--bad)">← invariant broken here</b>' : '';
  $('eventNow').innerHTML = `<span class="muted">${fmtMs(st.t)} · step ${fmtInt(i)} of ${fmtInt(steps.length - 1)} · ${esc(st.kind)}</span><br>${esc(st.text)}${vio}`;
  const from = Math.max(0, i - 40), to = Math.min(steps.length, i + 60);
  let html = '';
  for (let k = from; k < to; k++) {
    const s = steps[k];
    let cls = k === i ? 'cur' : '';
    if (s.kind === 'fault') cls += ' fault';
    if (k === S.violationStep) cls += ' violation';
    html += `<div class="${cls}" data-k="${k}"><span class="t">${(s.t / 1000).toFixed(1)}</span>${esc(s.text)}</div>`;
  }
  const list = $('eventList');
  list.innerHTML = html;
  const cur = list.querySelector('.cur');
  if (cur) list.scrollTop = cur.offsetTop - list.clientHeight / 3;
}

$('eventList').addEventListener('click', (e) => {
  const d = e.target.closest('[data-k]');
  if (d) { pause(); seek(S.times[+d.dataset.k]); }
});

// ---------------------------------------------------------------- timeline

function renderScrub() {
  const canvas = $('scrub');
  const { ctx, w, h } = setupCanvas(canvas, 46);
  const x = (t) => 6 + (t / S.end) * (w - 12);
  ctx.fillStyle = '#18202b';
  ctx.fillRect(6, 14, w - 12, 18);
  ctx.fillStyle = '#ffcc4d';
  for (const t of S.leaderTimes) ctx.fillRect(x(t), 26, 1, 6);
  for (const t of S.faultTimes) { ctx.fillStyle = '#ff8f5c'; ctx.fillRect(x(t) - 1, 14, 2, 12); }
  if (S.violationT != null) {
    ctx.fillStyle = COLORS.bad;
    ctx.fillRect(x(S.violationT) - 2, 8, 4, 30);
    ctx.font = '11px system-ui';
    ctx.fillText('violation', Math.min(w - 60, x(S.violationT) + 5), 10);
  }
  // Legend: the label in grey, the swatch in the colour it stands for.
  ctx.font = '10px system-ui';
  let lx = 6;
  for (const [label, col] of [['faults ', '#ff8f5c'], ['   elections ', '#ffcc4d']]) {
    ctx.fillStyle = '#7d8da1'; ctx.fillText(label, lx, 44); lx += ctx.measureText(label).width;
    ctx.fillStyle = col; ctx.fillText('▮', lx, 44); lx += ctx.measureText('▮').width;
  }
  const px = x(S.t);
  ctx.fillStyle = '#5cc8ff';
  ctx.fillRect(px - 1, 4, 2, 36);
  ctx.beginPath(); ctx.moveTo(px - 6, 4); ctx.lineTo(px + 6, 4); ctx.lineTo(px, 11); ctx.fill();
}

function scrubTo(ev) {
  const r = $('scrub').getBoundingClientRect();
  const f = Math.min(1, Math.max(0, (ev.clientX - r.left - 6) / (r.width - 12)));
  seek(f * S.end);
}
let dragging = false;
$('scrub').addEventListener('pointerdown', (e) => { if (!S.trace) return; dragging = true; pause(); $('scrub').setPointerCapture(e.pointerId); scrubTo(e); });
$('scrub').addEventListener('pointermove', (e) => { if (dragging) scrubTo(e); });
$('scrub').addEventListener('pointerup', () => { dragging = false; });

// ---------------------------------------------------------------- history

function renderHistory() {
  const svg = $('history');
  svg.innerHTML = '';
  const tr = S.trace;
  const nc = tr.config.clients;
  const w = svg.clientWidth || 900, laneH = 26, top = 6;
  const h = top + nc * laneH + 18;
  svg.setAttribute('viewBox', `0 0 ${w} ${h}`);
  svg.style.height = h + 'px';
  const x = (t) => 40 + (t / S.end) * (w - 50);
  for (let c = 0; c < nc; c++) {
    const t = el('text', { x: 6, y: top + c * laneH + 16, fill: '#9fe7c1', 'font-size': 12, 'font-weight': 600 }, svg);
    t.textContent = `c${c}`;
    el('line', { x1: 40, x2: w - 10, y1: top + c * laneH + laneH - 2, y2: top + c * laneH + laneH - 2, stroke: '#1b2533' }, svg);
  }
  const best = new Set(tr.verdict.linearizability.best_order || []);
  for (const op of tr.history) {
    const y = top + op.client * laneH + 4;
    const x1 = x(op.call), x2 = op.ret != null ? x(op.ret) : x(S.end);
    const type = op.op.type;
    let fill = type === 'Get' ? '#2b7a78' : type === 'Put' ? '#2d5f9a' : '#6b4fa0';
    let opacity = 0.9;
    if (S.failKey != null && op.op.key !== S.failKey) opacity = 0.25;
    if (op.id === S.culprit) fill = COLORS.bad;
    const rect = el('rect', {
      x: x1, y, width: Math.max(2, x2 - x1), height: laneH - 10, rx: 3, fill, opacity,
      stroke: op.id === S.culprit ? '#fff' : best.has(op.id) ? '#dbe4ee' : 'none', 'stroke-width': op.id === S.culprit ? 1.5 : 0.5,
      'stroke-dasharray': op.ret == null ? '3 3' : '', 'data-id': op.id,
    }, svg);
    if (op.ret == null) rect.setAttribute('fill-opacity', 0.35);
  }
  S.histPlayhead = el('line', { y1: 0, y2: h - 14, stroke: '#5cc8ff', 'stroke-width': 1.5 }, svg);
  S.histX = x;
  const axis = el('text', { x: 40, y: h - 3, fill: '#7d8da1', 'font-size': 10 }, svg);
  axis.textContent = `0 ms → ${fmtMs(S.end)}   ·   teal: get   blue: put   purple: append   dashed: never answered (may or may not have happened)`;
}

$('history').addEventListener('mousemove', (e) => {
  const tip = $('tooltip');
  const id = e.target.getAttribute && e.target.getAttribute('data-id');
  if (id == null || !S.trace) { tip.hidden = true; return; }
  const op = S.trace.history[+id];
  const when = op.ret != null ? `${fmtMs(op.call)} → ${fmtMs(op.ret)}` : `${fmtMs(op.call)} → never answered`;
  const culprit = op.id === S.culprit ? '<br><b style="color:var(--bad)">No valid ordering can explain this answer.</b>' : '';
  tip.innerHTML = `<b>c${op.client}</b> ${esc(describeOp(op))}<br><span class="muted">${when} · ${op.attempts} attempt(s)</span>${culprit}`;
  tip.hidden = false;
  tip.style.left = Math.min(window.innerWidth - 350, e.clientX + 12) + 'px';
  tip.style.top = e.clientY + 14 + 'px';
});
$('history').addEventListener('mouseleave', () => { $('tooltip').hidden = true; });
$('history').addEventListener('click', (e) => {
  const id = e.target.getAttribute && e.target.getAttribute('data-id');
  if (id != null) { pause(); seek(S.trace.history[+id].call); }
});

function describeOp(op) {
  const k = 'xyzwuv'[op.op.key];
  const base = op.op.type === 'Get' ? `get(${k})` : `${op.op.type.toLowerCase()}(${k}, "${op.op.value}")`;
  if (op.result == null) return `${base} → ? (timed out)`;
  return op.op.type === 'Get' ? `${base} → "${op.result}"` : `${base} → ok`;
}

// ---------------------------------------------------------------- playback

function seek(t) {
  if (!S.trace) return;
  S.t = Math.max(0, Math.min(S.end, t));
  render();
}

function render() {
  const i = stepAt(S.t);
  const state = S.states[i];
  if (i !== S.cur) {
    S.cur = i;
    renderClusterState(state);
    renderLogs(state);
    renderEvents(i);
  }
  renderMessages();
  renderScrub();
  if (S.histPlayhead) {
    const x = S.histX(S.t);
    S.histPlayhead.setAttribute('x1', x);
    S.histPlayhead.setAttribute('x2', x);
  }
  $('clock').textContent = fmtMs(S.t);
}

function frame(now) {
  if (S.playing) {
    const dt = Math.min(100, now - S.lastFrame);
    S.t += dt * 1000 * S.speed;
    if (S.t >= S.end) { S.t = S.end; pause(); }
    render();
  }
  S.lastFrame = now;
  requestAnimationFrame(frame);
}

function play() { if (!S.trace) return; if (S.t >= S.end) S.t = 0; S.playing = true; $('playBtn').textContent = '❚❚'; }
function pause() { S.playing = false; $('playBtn').textContent = '▶'; }
function stepBy(d) {
  if (!S.trace) return;
  pause();
  const i = Math.max(0, Math.min(S.times.length - 1, stepAt(S.t) + d));
  seek(S.times[i]);
}

$('playBtn').onclick = () => (S.playing ? pause() : play());
$('backBtn').onclick = () => stepBy(-1);
$('fwdBtn').onclick = () => stepBy(1);
$('speed').onchange = (e) => { S.speed = +e.target.value; };
$('jumpBtn').onclick = jumpToViolation;

function jumpToViolation() {
  if (S.violationT == null) return;
  pause();
  if (S.violationStep != null) seek(S.times[S.violationStep]);
  else seek(S.violationT);
}

document.addEventListener('keydown', (e) => {
  const tgt = e.target && e.target.matches ? e.target : document.body;
  if (tgt.matches('input, select, textarea')) return;
  if (e.key === ' ' && !tgt.closest('button, .bug, .node')) { e.preventDefault(); S.playing ? pause() : play(); }
  else if (e.key === 'ArrowLeft') stepBy(e.shiftKey ? -20 : -1);
  else if (e.key === 'ArrowRight') stepBy(e.shiftKey ? 20 : 1);
  else if (e.key === 'j') jumpToViolation();
  else if (e.key === 'Escape') closePopover();
});

// ---------------------------------------------------------------- runs

async function runConfig(cfg, keepTime = false) {
  try {
    const trace = await backendRun(cfg);
    loadTrace(trace, keepTime);
    S.violationNodes = trace.verdict.invariant ? trace.verdict.invariant.nodes : null;
    return trace;
  } catch (e) { showError(e); return null; }
}

$('runBtn').onclick = async () => {
  pause();
  $('story').innerHTML = '';
  const seed = Math.max(0, Math.floor(+$('seed').value || 0));
  await runConfig({ seed, bug: S.bug, nodes: +$('nodes').value });
  $('editNote').textContent = '';
  play();
};

$('controlBtn').onclick = async () => {
  if (!S.trace) return;
  pause();
  const bug = S.trace.config.bug;
  const tr = await runConfig(Object.assign({}, S.trace.config, { bug: 'none' }));
  if (tr) {
    $('editNote').innerHTML = tr.verdict.ok
      ? `Same seed, same ${tr.config.faults.length} faults, correct Raft: <b style="color:var(--good)">passed</b>. So the failure comes from the <b>${esc(bug)}</b> bug, not from the faults.`
      : `Correct Raft also failed on this schedule. That would be a real bug in the lab: please report seed ${tr.config.seed}.`;
  }
};

$('huntBtn').onclick = hunt;

async function hunt() {
  if (S.hunting) return;
  pause();
  S.hunting = true;
  $('huntBtn').disabled = true;
  $('story').innerHTML = '';
  $('editNote').textContent = '';
  const status = $('huntStatus');
  const maxRuns = +$('maxRuns').value;
  const started = performance.now();
  status.innerHTML = '<span class="big">Searching…</span>';
  try {
    const report = await backendHunt({ seed: 1, bug: S.bug, nodes: +$('nodes').value }, maxRuns, (runs) => {
      const secs = (performance.now() - started) / 1000;
      status.innerHTML = `<span class="big">${fmtInt(runs)}</span> runs · ${fmtInt(Math.round(runs / Math.max(secs, 0.001)))}/s`;
    });
    if (report) showHunt(report);
  } catch (e) {
    showError(e);
    status.textContent = '';
  } finally {
    S.hunting = false;
    $('huntBtn').disabled = false;
  }
}

function showHunt(r) {
  const status = $('huntStatus');
  if (!r.found) {
    status.innerHTML = `<span class="big">No failure</span> in ${fmtInt(r.runs)} runs (${(r.search_ms / 1000).toFixed(1)} s).`;
    $('story').innerHTML = S.bug === 'none'
      ? `Correct Raft survived ${fmtInt(r.runs)} runs of partitions, crashes, bounces, clock skew, lost and duplicated messages. That's the control group.`
      : 'Try more runs, or a different cluster size.';
    return;
  }
  const rate = Math.round(r.runs / Math.max(r.search_ms / 1000, 0.001));
  status.innerHTML = `<span class="big" style="color:var(--bad)">Found it.</span> Seed ${fmtInt(r.seed)}, run #${fmtInt(r.runs)}, ${(r.search_ms / 1000).toFixed(2)} s (${fmtInt(rate)} runs/s).`;
  const faults = r.minimized_faults.map((f) =>
    `<li data-t="${f.at}"><span class="t">${fmtMs(f.at)}</span> ${esc(describeFault(f))}</li>`).join('');
  $('story').innerHTML =
    `Shrunk ${r.original_faults.length} faults to <b>${r.minimized_faults.length}</b> in ${r.shrink_runs} re-runs. ` +
    `Caught by the <b>${r.caught_by === 'invariant' ? 'invariant monitor' : 'history checker'}</b>. ` +
    (r.minimized_faults.length ? 'The faults that matter:' : 'It fails with <b>no faults at all</b>: ordinary timing is enough.') +
    `<ol>${faults}</ol>`;
  for (const li of $('story').querySelectorAll('li')) li.onclick = () => { pause(); seek(Math.max(0, +li.dataset.t - 50000)); };
  if (r.trace) {
    loadTrace(r.trace);
    S.violationNodes = r.trace.verdict.invariant ? r.trace.verdict.invariant.nodes : null;
    // Start a little before the trouble and play in slow motion.
    seek(Math.max(0, (S.violationT ?? 0) - 1200000));
    play();
  }
}

function describeFault(f) {
  switch (f.type) {
    case 'partition': return `partition ${f.groups.map((g) => g.map((n) => 'n' + n).join(' ')).join(' | ')}`;
    case 'isolate-leader': return 'isolate the leader';
    case 'heal': return 'heal the network';
    case 'crash': return `crash n${f.node}`;
    case 'crash-leader': return 'crash the leader';
    case 'restart': return `restart n${f.node}`;
    case 'restart-all': return 'restart crashed nodes';
    case 'clock-skew': return `n${f.node} clock at ${f.percent}%`;
    default: return f.type;
  }
}

// ------------------------------------------------------ fault injection

function openPopover(i, x, y) {
  if (!S.trace) return;
  pause();
  const v = S.states[S.cur].nodes[i];
  const pop = $('popover');
  const at = Math.round(S.t);
  const opts = v && v.up
    ? [['Crash', { type: 'crash', node: i }], ['Isolate from the others', { type: 'partition', groups: [[i], [...Array(S.trace.config.nodes).keys()].filter((k) => k !== i)] }],
       ['Slow clock (25%)', { type: 'clock-skew', node: i, percent: 25 }], ['Fast clock (300%)', { type: 'clock-skew', node: i, percent: 300 }],
       ['Normal clock', { type: 'clock-skew', node: i, percent: 100 }]]
    : [['Restart', { type: 'restart', node: i }]];
  pop.innerHTML = `<div class="h"><span>n${i} at ${fmtMs(at)}</span><button class="x" aria-label="Close">×</button></div>`;
  pop.querySelector('.x').onclick = closePopover;
  for (const [label, kind] of opts) {
    const b = document.createElement('button');
    b.textContent = label;
    b.onclick = () => { closePopover(); injectFault(Object.assign({ at }, kind)); };
    pop.appendChild(b);
  }
  pop.hidden = false;
  pop.style.left = Math.min(window.innerWidth - 190, x + 8) + 'px';
  pop.style.top = Math.min(window.innerHeight - 220, y) + 'px';
  pop.querySelector('button:not(.x)').focus();
}
function closePopover() { $('popover').hidden = true; }
document.addEventListener('pointerdown', (e) => {
  if (!$('popover').hidden && !e.target.closest('.popover') && !e.target.closest('.node')) closePopover();
});
// The menu is position:fixed at the click point, so once the page scrolls it no longer sits by its node.
window.addEventListener('scroll', () => { if (!$('popover').hidden) closePopover(); }, { passive: true });

async function injectFault(fault) {
  const cfg = Object.assign({}, S.trace.config);
  cfg.faults = (cfg.faults || []).concat([fault]);
  const before = S.trace.verdict.ok;
  const tr = await runConfig(cfg, true);
  if (!tr) return;
  const now = tr.verdict.ok ? 'still passes' : 'now fails';
  $('editNote').innerHTML = `Added <b>${esc(describeFault(fault))}</b> at ${fmtMs(fault.at)} and replayed. Everything before that moment is identical (same seed, same choices). The run ${before === tr.verdict.ok ? now : '<b>' + now + '</b>'}.`;
}

$('healBtn').onclick = () => { if (S.trace) { pause(); injectFault({ at: Math.round(S.t), type: 'heal' }); } };

window.addEventListener('resize', () => {
  if (!S.trace) return;
  renderHistory();
  S.cur = -1;
  render();
});

// ---------------------------------------------------------------- boot

(async function boot() {
  try {
    await loadBugs();
    await runConfig({ seed: 1, bug: 'none', nodes: 5 });
    seek(250000);
    play();
  } catch (e) { showError(e); }
  requestAnimationFrame(frame);
})();
