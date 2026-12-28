// Runs the experiment in the Workers runtime, with segments in R2.
import init, { build, Merge, Searching } from "./pkg/engine.js";
import wasm from "./pkg/engine_bg.wasm";

const TAIL = 512 * 1024;
let ready, memory;

export default {
  async fetch(req, env) {
    memory ??= (await (ready ??= init({ module_or_path: wasm }))).memory;
    const url = new URL(req.url), p = (k) => url.searchParams.get(k);
    const t = Date.now();
    try {
      let out;
      if (url.pathname === "/build") {
        const b = build(+p("from"), +p("to"));
        out = { bytes: await put(env, p("key"), b) };
      } else if (url.pathname === "/merge") {
        const m = new Merge();
        for (const k of p("keys").split(",")) m.add(new Uint8Array(await (await env.BUCKET.get(k)).arrayBuffer()));
        out = { bytes: await put(env, p("key"), m.run()) };
      } else {
        out = await search(env, p("keys").split(","), p("q"));
      }
      return Response.json({ ...out, ms: Date.now() - t, wasmMB: memory.buffer.byteLength / 1048576 });
    } catch (e) {
      return new Response(String(e.stack ?? e), { status: 500 });
    }
  },
};

async function put(env, key, built) {
  const pack = built.pack();
  built.free();
  await env.BUCKET.put(key, pack);
  return pack.length;
}

async function search(env, keys, q) {
  const tails = await Promise.all(keys.map(async (k) => {
    const o = await env.BUCKET.get(k, { range: { suffix: TAIL } });
    return [o.size, new Uint8Array(await o.arrayBuffer())];
  }));
  const s = new Searching(q);
  for (const [size, tail] of tails) s.add(size, tail);
  let rounds = 1, requests = keys.length, bytes = tails.reduce((n, [, b]) => n + b.length, 0);
  for (;;) {
    const r = JSON.parse(s.run());
    if (r.hits) { s.free(); return { hits: r.hits, rounds, requests, KB: Math.round(bytes / 1024) }; }
    rounds++;
    await Promise.all(r.missing.map(async ([i, start, end]) => {
      const o = await env.BUCKET.get(keys[i], { range: { offset: start, length: end - start } });
      const b = new Uint8Array(await o.arrayBuffer());
      requests++; bytes += b.length;
      s.supply(i, start, b);
    }));
  }
}
