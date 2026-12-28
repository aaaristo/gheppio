# Step 0: Tantivy in a Cloudflare Worker

Throwaway code that answers the step 0 checks of [`DESIGN.md`](../../DESIGN.md). Run on 2026-12-28
with unpatched Tantivy 0.27.0, on a Mac, in Cloudflare's local runtime (wrangler 4.170.0), and in part
on Cloudflare itself with the **free** Workers plan. The paid plan's limits, and segments near 16 MB
on Cloudflare, are untested.

| Check | Result |
|---|---|
| 1. Compile and search through the block cache | Works, no patches. 3.2 MB, 1.05 MB gzipped |
| 2. Build without threads | Works |
| 3. Merge | Works. 46 MB of WebAssembly memory for a 16 MB result, 99 MB for 28 MB |
| 4. Search many segments | Works. 64 segments cold: 2 to 4 rounds, 126 to 215 requests. Warm: no requests |

The corpus is made up (Zipf word frequencies): 64,000 documents, 64 segments of 1 MB. Nine queries
were compared with one plain native Tantivy index, as 64 segments and merged into 8. Natively every
score is identical. In the Worker the order is the same, but one query's scores differ in the last bit.

## Findings

- **Settings that matter:** `docstore_compress_dedicated_thread: false`, `ReloadPolicy::Manual`,
  `single_segment_index_writer` and `merge_filtered_segments` instead of `IndexWriter`, and
  getrandom's `wasm_js` backend.
- **Scores depend on the maths library.** BM25 uses `ln()`, which differs in the last bit between this
  Mac and WebAssembly for 4,680 of 64,000 possible word weights (`cargo run --example ln`).
- **Pack in pieces.** A first version of `pack()` copied the segment and took the peak for 19 MB to
  147-188 MB. Handing over pieces without copying adds nothing to the merge's own peak.
- **Requests, not computing, decide the speed.** Locally, a warm search of 64 segments takes 4 to 18
  ms. Merging 64 segments into 8 cuts requests from 126-215 to 25-79.

## On Cloudflare, free plan

Segments of 1,000 documents (1 MB) in R2, three tries each, one location. Times are medians measured
inside the Worker. Results were not compared with plain Tantivy here.

| Segments | Cold search | Requests |
|---|---|---|
| 1 | 149-228 ms | 2-3 |
| 4 | 271-381 ms | 10-14 |
| 8 | 383-641 ms | 19-27 |
| 16 | 901 ms, 1 success in 9 tries | 53 |
| 32 | always refused | |

- One round costs roughly 75 ms. Warm searches need no rounds, but were timed only from the client
  (61-746 ms, including the network), because a Worker's clock stands still while it computes.
- **The free plan is too small.** Building 5,000 documents always exceeded the resource limits, 1,000
  documents often did (62 failed tries for 32 successes), and three of four merges did. The failures
  at 16 and 32 segments may partly be throttling after earlier ones.
- The Worker started in 11 ms.

## Peak WebAssembly memory (MB), locally

Including packing. JavaScript's own copies of the data come on top.

| Documents x segments | Build one | Merge input | Merge result | Merge peak |
|---|---|---|---|---|
| 10,000 x 2 | 43 | 11.1 | 10.3 | 35 |
| 4,000 x 8 | 30 | 21.3 | 15.7 | 46 |
| 16,000 x 2 | 49 | 16.8 | 15.7 | 46 |
| 10,000 x 4 | 43 | 22.3 | 19.3 | 68 |
| 30,000 x 2 | 74 | 29.7 | 28.2 | 99 |

## Running it

```sh
cargo test --test native -- --nocapture
cargo install wasm-bindgen-cli --version 0.2.131 --locked --root tools
npm install && ./build.sh
npx wrangler dev --local --port 8799          # in another terminal
echo SECRET=local > .dev.vars                 # before starting wrangler
cargo run --example expected 64000 > expected.json
SECRET=local node compare.mjs http://localhost:8799 64 1000 expected.json
node memory.mjs 10000 4
```

On Cloudflare: create the R2 bucket named in `wrangler.jsonc`, `npx wrangler deploy --secrets-file FILE`
with a `SECRET=...` line, then `node cloud.mjs URL 32 1000 expected.json`. On the paid plan, add
`"limits": { "cpu_ms": 120000 }`. Delete the Worker and the bucket afterwards. If Wrangler reports
`fetch failed` on a slow connection, set
`NODE_OPTIONS=--network-family-autoselection-attempt-timeout=3000`.
