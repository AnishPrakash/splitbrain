// Hunt worker: tests a batch of seeds with the WebAssembly core and reports
// the first one that fails (or null). One of these runs per CPU core.
'use strict';
let ready = null;

function load() {
  if (!ready) {
    ready = fetch('splitbrain.wasm')
      .then((r) => r.arrayBuffer())
      .then((b) => WebAssembly.instantiate(b, {}))
      .then(({ instance }) => instance.exports);
  }
  return ready;
}

function call(x, op, obj) {
  const bytes = new TextEncoder().encode(JSON.stringify(obj));
  const p = x.sb_alloc(bytes.length);
  new Uint8Array(x.memory.buffer, p, bytes.length).set(bytes);
  const n = x.sb_call(op, p, bytes.length);
  x.sb_free(p, bytes.length);
  return JSON.parse(new TextDecoder().decode(new Uint8Array(x.memory.buffer, x.sb_result_ptr(), n)));
}

self.onmessage = async (e) => {
  try {
    const x = await load();
    self.postMessage(call(x, 2, e.data));
  } catch (err) {
    self.postMessage({ error: String(err) });
  }
};
