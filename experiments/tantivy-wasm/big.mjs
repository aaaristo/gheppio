// Usage: SECRET=... node big.mjs URL [DOCS] — segments near the size cap, on the deployed Worker.
const [base, D = "30000"] = process.argv.slice(2), docs = +D;
async function get(path, q) {
  const t = Date.now();
  try {
    const r = await fetch(`${base}${path}?${new URLSearchParams(q)}`, {
      headers: { authorization: `Bearer ${process.env.SECRET}` }, signal: AbortSignal.timeout(120_000) });
    const text = await r.text(), clientMs = Date.now() - t;
    return r.ok ? { ...JSON.parse(text), clientMs } : { error: `${r.status} ${text.replace(/<[^>]*>|\s+/g, " ").trim().slice(0, 100)}`, clientMs };
  } catch (e) { return { error: String(e.cause ?? e), clientMs: Date.now() - t }; }
}
const mb = (x) => (x / 1048576).toFixed(1), median = (l) => l.sort((a, b) => a - b)[l.length >> 1];
const line = (r) => r.error ?? `${mb(r.size)} MB, footer ${mb(r.footer)} MB, wasm ${r.wasmMB} MB, ${r.clientMs} ms, isolate ${r.isolate}`;

// one at a time: requests can share an isolate and its 128 MB
const segs = [];
for (let i = 0; i < 8; i++) {
  const r = await get("/build", { key: `b${i}`, from: i * docs, to: (i + 1) * docs });
  console.log(`build ${docs} documents:`, line(r));
  if (!r.error) segs.push(r);
}
if (!process.env.SKIP_MERGES) for (const [k, d] of [[2, 10000], [2, 16000], [4, 10000], [2, 24000], [2, docs]]) {
  const parts = [];
  for (let i = 0; i < k; i++) {
    if (d === docs && segs[i]) { parts.push(segs[i]); continue; }
    parts.push(await get("/build", { key: `p${d}-${i}`, from: i * d, to: (i + 1) * d }));
  }
  if (parts.some((p) => p.error)) { console.log(`merge ${k} x ${d}: inputs failed`); continue; }
  console.log(`merge ${k} x ${d}:`, line(await get("/merge", { keys: parts.map((p) => p.key), key: "merged" })));
}
if (segs.length < 8) process.exit(1);
const all = [...segs];
await Promise.all([0, 1, 2, 3].map(async (w) => {
  for (let i = 8 + w; i < 64; i += 4) {
    let r;
    for (let a = 0; a < 3 && (!r || r.error); a++) r = await get("/copy", { from: `b${i % 8}`, key: `c${i}` });
    if (r.error) throw new Error(r.error);
    all[i] = { ...segs[i % 8], key: `c${i}` };
  }
}));
console.log("copied; total", mb(all.reduce((n, s) => n + s.size, 0)), "MB");
const ping = [];
for (let i = 0; i < 7; i++) ping.push((await get("/clear-nothing", { segments: "", q: "" })).clientMs);
console.log("network and start of a request:", median(ping), "ms");
const queries = ["nokagak", "fak nokak nokagak", '"cak dak"', "fak nokak@owner3", "zuv*"];
for (const k of [1, 8, 32, 64]) for (const q of queries) for (const cold of ["1", ""]) {
  const l = [];
  const segments = all.slice(0, k).map((s) => `${s.key}:${s.size}:${s.footer}`);
  // warm: one search first, uncounted, in case the last cold one ran elsewhere
  if (!cold) await get("/search", { segments, q, cold });
  for (let i = 0; i < 5; i++) l.push(await get("/search", { segments, q, cold }));
  const ok = l.filter((r) => !r.error), z = ok.at(-1);
  console.log(String(k).padStart(2), cold ? "cold" : "warm", q.padEnd(18), `ok ${ok.length}/5`,
    z ? `client ${median(ok.map((r) => r.clientMs))} ms (${Math.min(...ok.map((r) => r.clientMs))}-${Math.max(...ok.map((r) => r.clientMs))}), rounds ${z.rounds}, requests ${z.requests}, MB ${(z.KB / 1024).toFixed(1)}, cached ${z.cachedMB}, wasm ${z.wasmMB}, isolates ${new Set(ok.map((r) => r.isolate)).size}` : "",
    l.find((r) => r.error)?.error ?? "");
}
