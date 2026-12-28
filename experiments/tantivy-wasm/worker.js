// Runs the experiment in the Workers runtime, with segments in R2. Every request needs the secret.
import init, { build, Merge, Searching, Segment } from "./pkg/engine.js";
import wasm from "./pkg/engine_bg.wasm";

let ready, memory, isolate;
const open = new Map(); // key -> Segment, kept between requests

export default {
  async fetch(req, env) {
    if (!env.SECRET || req.headers.get("authorization") !== `Bearer ${env.SECRET}`) return new Response("no", { status: 401 });
    memory ??= (await (ready ??= init({ module_or_path: wasm }))).memory;
    isolate ??= crypto.randomUUID().slice(0, 8);
    const url = new URL(req.url), p = (k) => url.searchParams.get(k), t = Date.now();
    try {
      let out;
      if (url.pathname === "/build") out = await put(env, p("key"), build(+p("from"), +p("to")));
      else if (url.pathname === "/merge") {
        const m = new Merge();
        for (const k of p("keys").split(",")) {
          const o = await env.BUCKET.get(k);
          m.start(o.size);
          for await (const c of o.body) m.chunk(c);
        }
        out = await put(env, p("key"), m.run());
      } else if (url.pathname === "/copy") {
        const o = await env.BUCKET.get(p("from"));
        await env.BUCKET.put(p("key"), o.body);
        out = { key: p("key"), size: o.size };
      } else if (url.pathname === "/clear") {
        const l = await env.BUCKET.list({ limit: 1000 });
        if (l.objects.length) await env.BUCKET.delete(l.objects.map((o) => o.key));
        out = { deleted: l.objects.length };
      } else {
        // segments as "key:size:footer", as a manifest would list them
        out = await search(env, p("segments").split(",").map((s) => s.split(":")), p("q"), p("cold"));
      }
      return Response.json({ ...out, ms: Date.now() - t, wasmMB: Math.round(memory.buffer.byteLength / 1048576), isolate });
    } catch (e) {
      return new Response(String(e.stack ?? e), { status: 500 });
    }
  },
};

async function put(env, key, built) {
  const packed = built.pack(), size = packed.size(), footer = packed.footer();
  const { readable, writable } = new FixedLengthStream(size);
  const done = env.BUCKET.put(key, readable), w = writable.getWriter();
  for (let c; (c = packed.next()).length; ) await w.write(c);
  await w.close();
  await done;
  packed.free();
  return { key, size, footer };
}

async function search(env, segments, q, cold) {
  if (cold) { for (const s of open.values()) s.free(); open.clear(); }
  let rounds = 0, requests = 0, bytes = 0;
  const get = async (key, offset, length) => {
    const b = new Uint8Array(await (await env.BUCKET.get(key, { range: { offset, length } })).arrayBuffer());
    requests++; bytes += b.length;
    return b;
  };
  const absent = segments.filter(([k]) => !open.has(k));
  if (absent.length) rounds++;
  await Promise.all(absent.map(async ([k, size, footer]) => {
    const b = await get(k, size - footer, +footer);
    if (!open.has(k)) open.set(k, new Segment(+size, b));
  }));
  const s = new Searching(q);
  for (const [k] of segments) s.add(open.get(k));
  for (;;) {
    const r = JSON.parse(s.run());
    if (r.hits) {
      s.free();
      const cachedMB = +([...open.values()].reduce((n, s) => n + s.cached(), 0) / 1048576).toFixed(1);
      return { hits: r.hits, rounds, requests, KB: Math.round(bytes / 1024), cachedMB };
    }
    rounds++;
    await Promise.all(r.missing.map(async ([i, start, end]) => s.supply(i, start, await get(segments[i][0], start, end - start))));
  }
}
