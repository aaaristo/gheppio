// Usage: SECRET=... node compare.mjs URL SEGMENTS DOCS expected.json
// Builds, merges and searches in the Worker, and compares with plain Tantivy.
import { readFileSync } from "node:fs";
const [base, S, D, file] = process.argv.slice(2), n = +S, docs = +D;
const expected = JSON.parse(readFileSync(file));
const get = async (path, q) => {
  const t = Date.now();
  const r = await fetch(`${base}${path}?${new URLSearchParams(q)}`, { headers: { authorization: `Bearer ${process.env.SECRET}` } });
  if (!r.ok) throw new Error(`${path} ${r.status}: ${(await r.text()).slice(0, 300)}`);
  return { ...(await r.json()), clientMs: Date.now() - t };
};
const show = ({ hits, key, ...o }) => Object.entries(o).map(([k, v]) => `${k} ${v}`).join("  ");
const spec = (l) => l.map((s) => `${s.key}:${s.size}:${s.footer}`).join(",");
const segs = [], merged = [];
for (let i = 0; i < n; i++) segs.push(await get("/build", { key: `s${i}`, from: i * docs, to: (i + 1) * docs }));
console.log("last build ", show(segs.at(-1)));
for (let i = 0; i < n; i += 8) merged.push(await get("/merge", { keys: segs.slice(i, i + 8).map((s) => s.key), key: `m${i}` }));
console.log("last merge ", show(merged.at(-1)));
let failed = 0;
for (const list of [segs, merged]) for (const { q, hits } of expected) for (const cold of ["1", ""]) {
  const r = await get("/search", { segments: spec(list), q, cold });
  const cut = hits.at(-1)?.[0];
  const exact = JSON.stringify(hits.map((h) => h[0])) === JSON.stringify(r.hits.map((h) => h[0]));
  // logarithms differ in the last bit between maths libraries, so scores may too;
  // ids tied with the last score may legitimately differ
  const close = hits.length === r.hits.length && hits.every((h, i) => Math.abs(h[0] - r.hits[i][0]) <= 1e-6 * h[0]);
  const ok = close && hits.every((h, i) => h[0] === cut || h[1] === r.hits[i][1]);
  failed += !ok;
  console.log(!ok ? "DIFFERENT" : exact ? "same     " : "last digit", String(list.length).padStart(3), cold ? "cold" : "warm", q.padEnd(20), show(r));
}
process.exit(failed ? 1 : 0);
