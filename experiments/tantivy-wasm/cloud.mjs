// Usage: SECRET=... node cloud.mjs URL SEGMENTS DOCS expected.json [REPEAT]
// Like compare.mjs, but for a deployed Worker: keeps going after failures, and reports medians.
import { readFileSync } from "node:fs";
const [base, S, D, file, R = "5"] = process.argv.slice(2), n = +S, docs = +D;
const expected = JSON.parse(readFileSync(file));
async function get(path, q) {
  const t = Date.now();
  try {
    const r = await fetch(`${base}${path}?${new URLSearchParams(q)}`, {
      headers: { authorization: `Bearer ${process.env.SECRET}` }, signal: AbortSignal.timeout(90_000) });
    const text = await r.text(), clientMs = Date.now() - t;
    if (!r.ok) return { error: `${r.status} ${/Error<\/span>\s*<span[^>]*>(\d+)|error code: (\d+)|(exceeded[^<]*|Too many[^<\n]*)/i.exec(text)?.slice(1).find(Boolean) ?? text.trim().slice(0, 80)}`, clientMs };
    return { ...JSON.parse(text), clientMs };
  } catch (e) { return { error: String(e.cause ?? e), clientMs: Date.now() - t }; }
}
const tally = (l) => { const c = {}; for (const e of l) c[e] = (c[e] ?? 0) + 1; return JSON.stringify(c); };
const median = (l) => l.sort((a, b) => a - b)[l.length >> 1];
const segs = Array(n), fails = [];
let next = 0;
await Promise.all([1, 2, 3].map(async () => {
  for (let i; (i = next++) < n; ) for (let a = 0; a < 30 && !segs[i]; a++) {
    const r = await get("/build", { key: `s${i}`, from: i * docs, to: (i + 1) * docs });
    if (r.error) { fails.push(r.error); await new Promise((f) => setTimeout(f, 500)); } else segs[i] = r;
  }
}));
console.log(`built ${segs.filter(Boolean).length} of ${n}; failed tries ${tally(fails)}`);
if (segs.includes(undefined)) process.exit(1);
for (const k of [2, 4, 8, 16]) if (k <= n) {
  const r = await get("/merge", { keys: segs.slice(0, k).map((s) => s.key), key: `m${k}` });
  console.log(`merge ${k}:`, r.error ?? `${(r.size / 1048576).toFixed(1)} MB, wasm ${r.wasmMB} MB, ${r.clientMs} ms`);
}
const ping = [];
for (let i = 0; i < 5; i++) ping.push((await get("/clear-nothing", { segments: "", q: "" })).clientMs);
console.log("a request that does nothing useful:", median(ping), "ms");
for (const k of [1, 4, 8, 16, 32, 64]) if (k <= n) for (const { q } of [expected[2], expected[3], expected[8]]) for (const cold of ["1", ""]) {
  const l = [];
  for (let i = 0; i < +R; i++) l.push(await get("/search", { segments: segs.slice(0, k).map((s) => `${s.key}:${s.size}:${s.footer}`), q, cold }));
  const ok = l.filter((r) => !r.error), z = ok.at(-1);
  console.log(String(k).padStart(2), cold ? "cold" : "warm", q.padEnd(18), `ok ${ok.length}/${l.length}`,
    z ? `worker ${median(ok.map((r) => r.ms))} ms, client ${median(ok.map((r) => r.clientMs))} ms, rounds ${z.rounds}, requests ${z.requests}, KB ${z.KB}, wasm ${z.wasmMB} MB` : "",
    ok.length < l.length ? tally(l.filter((r) => r.error).map((r) => r.error)) : "");
}
