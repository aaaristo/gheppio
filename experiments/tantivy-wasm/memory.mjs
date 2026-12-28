// Usage: node memory.mjs DOCS SEGMENTS — peak WebAssembly memory, each step in a fresh instance.
import { readFileSync } from "node:fs";
const [docs, segs] = process.argv.slice(2).map(Number);
const wasm = readFileSync(new URL("./pkg/engine_bg.wasm", import.meta.url));
let n = 0;
async function fresh() {
  const m = await import(`./pkg/engine.js?${n++}`);
  const { memory } = m.initSync({ module: wasm });
  return [m, () => Math.round(memory.buffer.byteLength / 1048576)];
}
const mb = (x) => +(x / 1048576).toFixed(1);
const all = (p) => { const l = []; for (let c; (c = p.next()).length; ) l.push(c); return Buffer.concat(l); };
const packs = [], out = { docs, segs };
for (let i = 0; i < segs; i++) {
  const [m, mem] = await fresh();
  const t = Date.now(), b = m.build(i * docs, (i + 1) * docs);
  Object.assign(out, { buildMs: Date.now() - t, buildPeakMB: mem() });
  packs.push(all(b.pack()));
  Object.assign(out, { packMB: mb(packs.at(-1).length), buildPackPeakMB: mem() });
}
if (segs > 1) {
  const [m, mem] = await fresh(), g = new m.Merge();
  for (const p of packs) { g.start(p.length); g.chunk(p); }
  out.inputsMB = mb(packs.reduce((a, p) => a + p.length, 0));
  const t = Date.now(), b = g.run();
  Object.assign(out, { mergeMs: Date.now() - t, mergePeakMB: mem() });
  out.mergedMB = mb(all(b.pack()).length);
  out.mergePackPeakMB = mem();
}
console.log(JSON.stringify(out));
