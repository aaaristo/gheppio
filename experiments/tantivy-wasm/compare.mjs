// Usage: node compare.mjs expected.json — builds, merges and searches in the running Worker.
import { readFileSync } from "node:fs";
const base = "http://localhost:8799", expected = JSON.parse(readFileSync(process.argv[2]));
const get = async (path, q) => {
  const r = await fetch(`${base}${path}?${new URLSearchParams(q)}`);
  if (!r.ok) throw new Error(`${path}: ${await r.text()}`);
  return r.json();
};
const S = 32, D = 2000, keys = [];
let last;
for (let i = 0; i < S; i++) {
  keys.push(`s${i}`);
  last = await get("/build", { key: `s${i}`, from: i * D, to: (i + 1) * D });
}
console.log("last build", last);
const merged = [];
for (let i = 0; i < S; i += 8) {
  merged.push(`m${i}`);
  console.log("merge 8", await get("/merge", { keys: keys.slice(i, i + 8), key: `m${i}` }));
}
let failed = 0;
for (const [name, ks] of [["32 segments", keys], ["4 merged", merged]]) for (const { q, hits } of expected) {
  const r = await get("/search", { keys: ks, q });
  // tied hits may legitimately differ in id at the cut, so ids are checked above the last score
  const cut = hits.at(-1)?.[0];
  const exact = JSON.stringify(hits.map((h) => h[0])) === JSON.stringify(r.hits.map((h) => h[0]));
  // logarithms differ in the last bit between maths libraries, so scores may too
  const close = hits.length === r.hits.length && hits.every((h, i) => Math.abs(h[0] - r.hits[i][0]) <= 1e-6 * h[0]);
  const ok = close && hits.every((h, i) => h[0] === cut || h[1] === r.hits[i][1]);
  failed += !ok;
  console.log(!ok ? "DIFFERENT" : exact ? "same" : "same order, last bit of a score differs", name, q.padEnd(24), `rounds ${r.rounds} requests ${r.requests} KB ${r.KB} ms ${r.ms} wasmMB ${r.wasmMB}`);
}
process.exit(failed ? 1 : 0);
