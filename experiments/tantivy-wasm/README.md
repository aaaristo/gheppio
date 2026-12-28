# Step 0: Tantivy in a Cloudflare Worker

Throwaway code that answers the step 0 checks of [`DESIGN.md`](../../DESIGN.md). Run on 2026-12-28
with unpatched Tantivy 0.27.0, on a Mac, in Cloudflare's local runtime (wrangler 4.170.0), and on
Cloudflare itself.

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

## On Cloudflare, paid plan

Run on 2026-12-28 from one location. Nine queries, cold and warm, on 64 small segments and merged into
8: same hits and order as plain native Tantivy, with one query's scores differing in the last digit.

**Indexing is fine.** 30,000 documents (15 MB) take 11 to 21 s including upload and 81 MB of
WebAssembly memory. Merges worked at every size tried: 16 MB in 3.3 s, 28 MB in 6.1 s with 98 MB.

**Cold searches depend on the number of segments.** Segments of 15 MB; medians of five, seen by the
client, of which about 70 to 110 ms is the network. For 64 segments, 8 different ones were copied.

| Segments (total) | Cold, first version | Cold, dictionary in the footer | Warm |
|---|---|---|---|
| 1 (15 MB) | 0.4-0.8 s | 0.2-0.9 s | 0.05-0.3 s |
| 8 (120 MB) | 0.8-2.1 s | 0.5-1.9 s | 0.06-0.2 s |
| 32 (490 MB) | 2.3-6.6 s | 1.1-6.1 s | 0.08-0.6 s |
| 64 (980 MB) | 4.5-21 s | 2.6-12 s | 0.08-1.2 s |

- The first version looked words up in three rounds of small reads. Keeping the whole dictionary (about
  540 KB of 15 MB) and the start of each field's index in the footer cut 7-9 rounds to 3-4, and
  requests on 64 segments from 288-794 to 88-418. Phrases gain least: they read many positions.
- Requests are the limit: a Worker has 6 connections, so 330 requests are 55 or more steps in a row.
- **64 segments don't fit in memory.** One search holds up to 112 MB of blocks, and WebAssembly memory
  reached 147-152 MB, over the documented 128 MB. Cloudflare didn't stop it, but may.

## On Cloudflare, free plan

A plain Worker is too limited: 10 ms of CPU and 50 storage requests per request. Building 5,000
documents was always refused and 1,000 often. Searching up to 8 segments of 1 MB worked (0.4-0.6 s
cold); 16 needed 53 requests and was almost always refused. Durable Objects, whose documented CPU
limit is 30 s, were not tried.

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
with a `SECRET=...` line, then `compare.mjs` with its URL, and `node big.mjs URL` for
segments of 15 MB. On the free plan, remove `limits` from `wrangler.jsonc` and use `cloud.mjs`. Delete the Worker and the bucket afterwards. If Wrangler reports
`fetch failed` on a slow connection, set
`NODE_OPTIONS=--network-family-autoselection-attempt-timeout=3000`.
