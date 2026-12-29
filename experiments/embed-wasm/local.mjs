// Usage: node local.mjs MODEL.rnem   Starts the Worker locally, a fresh one per case, and prints its peak memory.
import { spawn, execFileSync } from "node:child_process";
import { readFileSync, existsSync, writeFileSync } from "node:fs";
const model = process.argv[2], port = 8797, base = `http://127.0.0.1:${port}`;
let child;
async function start() {
  child = spawn("../tantivy-wasm/node_modules/.bin/wrangler", ["dev", "--local", "--port", String(port), "--inspector-port", "0"], { detached: true, stdio: "ignore" });
  for (let i = 0; i < 150; i++) { try { if ((await fetch(`${base}/words?n=16000`)).ok) return; } catch {} await new Promise((r) => setTimeout(r, 200)); }
  throw new Error("the Worker didn't start");
}
const stop = async () => { try { process.kill(-child.pid, "SIGTERM"); } catch {} await new Promise((r) => setTimeout(r, 1500)); };
const get = async (p, body) => { const r = await fetch(base + p, body ? { method: "POST", body } : {}); if (!r.ok) throw new Error(`${p}: ${(await r.text()).slice(0, 300)}`); return r.json(); };
const design = readFileSync("../../DESIGN.md", "utf8").split(/\s+/), text = (i) => design.slice(i * 350, i * 350 + 350).join(" ");
const q = "/embed?q=How+do+I+pay+an+invoice", S = "/search?meaning=1&q=How+do+I+pay+an+invoice";
if (!existsSync("data/uploaded")) {
  await start();
  for (const k of ["model", ...Array.from({ length: 8 }, (_, i) => `big${i}`), ...Array.from({ length: 4 }, (_, i) => `mid${i}`)]) await get(`/put?key=${k}`, readFileSync(k === "model" ? model : `data/${k}`));
  await stop(); writeFileSync("data/uploaded", "");
}
const cases = [
  ["query, model loaded for it", async () => [await get(q), await get(q)]],
  ["long passage", async () => [await get("/embed?passage=1", text(1)), await get("/embed?passage=1", text(2))]],
  ["query + search 120 MB", async () => [await get(S), await get(S)]],
  ["5 searches at once", async () => Promise.all([1, 2, 3, 4, 5].map(() => get(S)))],
  ["passage, drop, merge", async () => [await get("/embed?passage=1", text(1)), await get("/merge?drop=1"), await get(q)]],
  ["passage, drop, index", async () => [await get("/embed?passage=1", text(1)), await get("/index?drop=1"), await get(q)]],
  ["search during a merge", async () => [await get(S), ...(await Promise.all([get("/merge?drop=1"), get(S), get(S)]))]],
  ["2 merges, 2 searches at once", async () => [await get(S), ...(await Promise.all([get("/merge"), get("/merge"), get(S), get(S)]))]],
];
const T = "/search?q=x", plain = [
  ["search 120 MB", async () => [await get(T), await get(T)]],
  ["5 searches at once", async () => Promise.all([1, 2, 3, 4, 5].map(() => get(T)))],
  ["merge", async () => [await get("/merge")]],
  ["index", async () => [await get("/index")]],
  ["search during a merge", async () => Promise.all([get("/merge"), get(T), get(T)])],
  ["2 merges, 2 searches at once", async () => Promise.all([get("/merge"), get("/merge"), get(T), get(T)])],
];
const sets = { none: plain, 16000: cases, 64000: cases };
const only = process.argv[3]; // none, 16000 or 64000
for (const words of only ? [only] : ["none", 16000, 64000]) for (const [name, f] of sets[words]) {
  await start();
  try {
    await get(`/words?n=${+words || 0}`);
    const l = await f();
    console.log(String(words).padEnd(6), name.padEnd(30), "peak", String((await get("/words?n=1")).wasmMB).padStart(5), "MB  ", l.map((r) => `${r.ms}${r.loadMs ? ` (load ${r.loadMs})` : ""}`).join(", "), "ms");
  } catch (e) { console.log(words, name, String(e).slice(0, 300)); }
  await stop();
}
