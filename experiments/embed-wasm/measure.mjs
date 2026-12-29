// Usage: node measure.mjs MODEL.rnem [scenario words]   Peak WebAssembly memory, each case in a fresh process.
// Without a scenario, runs all of them. Segments are built once into data/.
import { readFileSync, writeFileSync, existsSync, mkdirSync, openSync, readSync } from "node:fs";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
const run = promisify(execFile), here = new URL(".", import.meta.url), me = new URL(import.meta.url).pathname;
const [file, scenario, w, arg] = process.argv.slice(2), words = +w;
const PART = 4 << 20, fd = openSync(file);
const read = (at, len) => { const b = Buffer.allocUnsafe(len); readSync(fd, b, 0, len, at); return b; };
const mb = (x) => +(x / 1048576).toFixed(1);

async function open(kind) {
  const m = await import(`./pkg/${kind}/engine.js`);
  const { memory } = m.initSync({ module: readFileSync(new URL(`pkg/${kind}/engine_bg.wasm`, here)) });
  return [m, () => mb(memory.buffer.byteLength)];
}
const all = (p) => { const l = []; for (let c; (c = p.next()).length; ) l.push(c); return Buffer.concat(l); };
const seg = (name) => readFileSync(new URL(`data/${name}`, here));
const footer = (b) => { const n = b.length; return b.readUInt32LE(n - 8) + b.readUInt32LE(n - 4) + 8; };

function load(m) {
  const len = m.model_len(read(0, 48), words), l = new m.Loading(len);
  for (let at = 0; at < len; at += PART) l.part(at, read(at, Math.min(PART, len - at)));
  return l.finish();
}
function embed(e, text, query) {
  const missing = JSON.parse(e.start(text, query));
  for (const [id, a, b] of missing) e.supply(id, read(a, b - a));
  const t = performance.now(), v = e.run();
  return { ms: Math.round(performance.now() - t), tokens: e.tokens(), missing: missing.length, v };
}
// real text: this repository's design document, in pieces of about 350 words
const design = readFileSync(new URL("../../DESIGN.md", here), "utf8").split(/\s+/);
const passages = (n) => Array.from({ length: n }, (_, i) => design.slice((i * 350) % (design.length - 350)).slice(0, 350).join(" "));
function search(m, names, q) {
  const s = new m.Searching(q), packs = names.map(seg);
  let bytes = 0;
  const opened = packs.map((b) => { const f = footer(b); bytes += f; return new m.Segment(b.length, b.subarray(b.length - f)); });
  opened.forEach((o) => s.add(o));
  for (;;) {
    const r = JSON.parse(s.run());
    if (r.hits) { s.free(); opened.forEach((o) => o.free()); return { hits: r.hits.length, readMB: mb(bytes) }; }
    for (const [i, a, b] of r.missing) { bytes += b - a; s.supply(i, a, packs[i].subarray(a, b)); }
  }
}
function merge(m, names) {
  const g = new m.Merge();
  for (const n of names) { const b = seg(n); g.start(b.length); for (let i = 0; i < b.length; i += 1 << 20) g.chunk(b.subarray(i, i + (1 << 20))); }
  return all(g.run().pack()).length;
}
const eight = Array.from({ length: 8 }, (_, i) => `big${i}`), four = Array.from({ length: 4 }, (_, i) => `mid${i}`);
const queries = ["bafak didak", "bak dak", '"bak dak"', "kak gufak"];

const cases = {
  async segment() { const [m] = await open("without"), [name, from, to] = arg.split(":"); writeFileSync(new URL(`data/${name}`, here), all(m.build(+from, +to).pack())); },
  async "query: model alone"() { const [m, mem] = await open("with"), e = load(m), a = mem(), r = embed(e, "How do I pay an invoice?", true); return { loadedMB: a, peakMB: mem(), ms: r.ms, tokens: r.tokens, missing: r.missing }; },
  async "query + search 8x15 MB"() { const [m, mem] = await open("with"), e = load(m), r = embed(e, "How do I pay an invoice?", true); let s; for (const q of queries) s = search(m, eight, q); return { peakMB: mem(), ...s, missing: r.missing }; },
  async "search 8x15 MB"() { const [m, mem] = await open("without"); let s; for (const q of queries) s = search(m, eight, q); return { peakMB: mem(), ...s }; },
  async "embed 3 long passages"() { const [m, mem] = await open("with"), e = load(m); const r = passages(3).map((p) => embed(e, p, false)); return { peakMB: mem(), ms: r.map((x) => x.ms).join("/"), tokens: r[0].tokens, missing: r.map((x) => x.missing).join("/") }; },
  async "index 5 MB"() { const [m, mem] = await open("without"); const n = all(m.build(0, 10000).pack()).length; return { peakMB: mem(), segmentMB: mb(n) }; },
  async "embed, then index 5 MB"() { const [m, mem] = await open("with"), e = load(m); embed(e, passages(1)[0], false); const n = all(m.build(0, 10000).pack()).length; return { peakMB: mem(), segmentMB: mb(n) }; },
  async "embed, drop model, index 5 MB"() { const [m, mem] = await open("with"), e = load(m); embed(e, passages(1)[0], false); e.free(); const n = all(m.build(0, 10000).pack()).length; return { peakMB: mem(), segmentMB: mb(n) }; },
  async "merge to 16 MB"() { const [m, mem] = await open("without"); const n = merge(m, four); return { peakMB: mem(), resultMB: mb(n) }; },
  async "merge to 16 MB, model stays"() { const [m, mem] = await open("with"), e = load(m); embed(e, "x", true); const n = merge(m, four); return { peakMB: mem(), resultMB: mb(n) }; },
  async "merge to 16 MB, model dropped"() { const [m, mem] = await open("with"), e = load(m); embed(e, "x", true); e.free(); const n = merge(m, four); return { peakMB: mem(), resultMB: mb(n) }; },
  async "index, drop, model again"() { const [m, mem] = await open("with"); all(m.build(0, 10000).pack()); const a = mem(), e = load(m); embed(e, "x", true); return { peakMB: mem(), afterIndexMB: a }; },
  async "compare 100,000 vectors"() { const [m, mem] = await open("without"), v = new m.Vectors(100000), q = new Int8Array(384).fill(3), t = performance.now(); for (let i = 0; i < 10; i++) v.best(q); return { peakMB: mem(), msEach: +((performance.now() - t) / 10).toFixed(1) }; },
};
if (scenario) { const r = await cases[scenario](); if (r) console.log(JSON.stringify(r)); process.exit(0); }

const one = async (name, w, a = "") => (await run("node", [me, file, name, String(w), a], { maxBuffer: 1 << 24 })).stdout.trim();
async function pool(jobs, n) { const out = []; await Promise.all(Array.from({ length: n }, async () => { for (let j; (j = jobs.shift()); ) out.push(await j()); })); return out; }
mkdirSync(new URL("data", here), { recursive: true });
const build = [...eight.map((n, i) => `${n}:${i * 30000}:${(i + 1) * 30000}`), ...four.map((n, i) => `${n}:${i * 8000}:${(i + 1) * 8000}`)].filter((a) => !existsSync(new URL(`data/${a.split(":")[0]}`, here)));
await pool(build.map((a) => () => one("segment", 0, a)), 4);
for (const name of Object.keys(cases).filter((c) => c !== "segment")) {
  const needs = /model|embed|query/.test(name);
  for (const w of needs ? [0, 16000, 64000] : [0]) console.log(name.padEnd(32), (needs ? `${w} words` : "no model").padEnd(12), await one(name, w));
}
