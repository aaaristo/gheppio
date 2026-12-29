// Tantivy and the model in one Worker. Local only: it has no access control.
import init, * as m from "./pkg/with/engine.js";
import wasm from "./pkg/with/engine_bg.wasm";
const PART = 4 << 20;
let ready, memory, model, words = 16000;
let loading = null; // { buffer, len, have: Set, parts } — a request never waits for another's promise
const range = async (env, key, offset, length) => new Uint8Array(await (await env.BUCKET.get(key, { range: { offset, length } })).arrayBuffer());

async function getModel(env) {
  let loadMs = 0;
  const t = Date.now();
  while (!model) {
    if (!loading) {
      const len = m.model_len(await range(env, "model", 0, 48), words);
      loading ??= { buffer: new m.Loading(len), len, have: new Set() };
    }
    const l = loading, n = Math.ceil(l.len / PART);
    const missing = Array.from({ length: n }, (_, i) => i).filter((i) => !l.have.has(i));
    // each request fetches what is missing, four at a time
    for (let i = 0; i < missing.length && !model; i += 4)
      await Promise.all(missing.slice(i, i + 4).filter((p) => !l.have.has(p)).map(async (p) => {
        const b = await range(env, "model", p * PART, Math.min(PART, l.len - p * PART));
        if (loading === l && !l.have.has(p)) { l.buffer.part(p * PART, b); l.have.add(p); }
      }));
    if (!model && loading === l && l.have.size === n) { loading = null; model = l.buffer.finish(); }
    loadMs = Date.now() - t;
  }
  return loadMs;
}
async function embed(env, text, query) {
  const loadMs = await getModel(env), e = model;
  const missing = JSON.parse(e.start(text, query)), got = [];
  for (let i = 0; i < missing.length; i += 6) got.push(...await Promise.all(missing.slice(i, i + 6).map(async ([id, a, b]) => [id, await range(env, "model", a, b - a)])));
  if (model !== e) return embed(env, text, query); // dropped meanwhile
  e.start(text, query); // another request may have used it while this one waited
  for (const [id, b] of got) e.supply(id, b);
  const v = e.run();
  return { loadMs, tokens: e.tokens(), missing: missing.length, first: v[0] };
}
async function search(env, names, q) {
  const sizes = await Promise.all(names.map(async (k) => (await env.BUCKET.head(k)).size));
  const open = await Promise.all(names.map(async (k, i) => {
    const d = new DataView((await range(env, k, sizes[i] - 8, 8)).buffer), f = d.getUint32(0, true) + d.getUint32(4, true) + 8;
    return new m.Segment(sizes[i], await range(env, k, sizes[i] - f, f));
  }));
  const s = new m.Searching(q);
  open.forEach((o) => s.add(o));
  for (;;) {
    const r = JSON.parse(s.run());
    if (r.hits) { s.free(); open.forEach((o) => o.free()); return { hits: r.hits.length }; }
    await Promise.all(r.missing.map(async ([i, a, b]) => s.supply(i, a, await range(env, names[i], a, b - a))));
  }
}
async function store(env, built) {
  const p = built.pack(), size = p.size(), { readable, writable } = new FixedLengthStream(size);
  const done = env.BUCKET.put("out/" + crypto.randomUUID(), readable), w = writable.getWriter();
  for (let c; (c = p.next()).length; ) await w.write(c);
  await w.close(); await done; p.free();
  return { segmentMB: +(size / 1048576).toFixed(1) };
}
const drop = () => { model?.free(); model = undefined; };
const big = Array.from({ length: 8 }, (_, i) => `big${i}`), mid = Array.from({ length: 4 }, (_, i) => `mid${i}`);
const work = {
  async put(env, p, req) { await env.BUCKET.put(p("key"), req.body); return {}; },
  async words(env, p) { words = +p("n"); return {}; },
  async embed(env, p, req) { return embed(env, req.method === "POST" ? await req.text() : p("q"), !p("passage")); },
  async search(env, p) { const e = p("meaning") ? await embed(env, p("q"), true) : {}; return { ...e, ...(await search(env, big, "bafak didak")) }; },
  async index(env, p) { if (p("drop")) drop(); return store(env, m.build(0, 10000)); },
  async merge(env, p) {
    if (p("drop")) drop();
    const g = new m.Merge();
    for (const k of mid) { const o = await env.BUCKET.get(k); g.start(o.size); for await (const c of o.body) g.chunk(c); }
    return store(env, g.run());
  },
};
export default {
  async fetch(req, env) {
    memory ??= (await (ready ??= init({ module_or_path: wasm }))).memory;
    const u = new URL(req.url), t = Date.now();
    try {
      const out = await work[u.pathname.slice(1)](env, (k) => u.searchParams.get(k), req);
      return Response.json({ ...out, ms: Date.now() - t, wasmMB: +(memory.buffer.byteLength / 1048576).toFixed(1) });
    } catch (e) { return new Response(String(e.stack ?? e), { status: 500 }); }
  },
};
