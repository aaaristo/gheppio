# Step 0: Tantivy in a Cloudflare Worker

Throwaway code that answers the step 0 checks of [`DESIGN.md`](../../DESIGN.md). Run on 2026-12-28
with unpatched Tantivy 0.27.0, on a Mac, in Cloudflare's local runtime (wrangler 4.170.0). **Not run
on Cloudflare itself yet**, so R2 delays, the CPU limit and the 128 MB limit are untested.

| Check | Result |
|---|---|
| 1. Compile and search through the block cache | Works, no patches. 3.2 MB, 1.05 MB gzipped |
| 2. Build without threads | Works |
| 3. Merge | Works. About 72 MB of WebAssembly memory for a 19 MB result, see below |
| 4. Search 32 segments | Works, 2 to 7 rounds and 58 to 193 requests per cold search. Warm searches not measured |

The corpus is made up (Zipf word frequencies): 64,000 documents, 32 segments of 1.6 MB. Nine queries
were compared with one plain native Tantivy index, as 32 segments and merged into 4. Natively every
score is identical. In the Worker the order is the same, but one query's scores differ in the last bit.

## Findings

- **Settings that matter:** `docstore_compress_dedicated_thread: false`, `ReloadPolicy::Manual`,
  `single_segment_index_writer` and `merge_filtered_segments` instead of `IndexWriter`, and
  getrandom's `wasm_js` backend.
- **Scores depend on the maths library.** BM25 uses `ln()`, which differs in the last bit between this
  Mac and WebAssembly for 4,680 of 64,000 possible word weights (`cargo run --example ln`).
- **Our packing wastes memory.** `pack()` holds several copies of a segment, taking the peak from about
  72 to 147-188 MB. It should write its output in pieces.
- **Requests, not computing, will decide the speed.** Merging 32 segments into 4 cuts requests from
  120-163 to 39-44 for typical queries. Each search also reads 512 KB from the end of every segment,
  more than the 265 KB footer; the manifest should store the footer's length.

## Peak WebAssembly memory (MB)

| Documents x segments | Build one | Merge input | Merge result | Merge peak | Peak after `pack()` |
|---|---|---|---|---|---|
| 2,000 x 8 | 22 | 12.7 | 8.4 | 29 | 69 |
| 10,000 x 2 | 43 | 11.1 | 10.3 | 34 | 93 |
| 10,000 x 4 | 43 | 22.3 | 19.3 | 72 | 147 |
| 20,000 x 2 | 62 | 20.7 | 19.3 | 71 | 183 |
| 5,000 x 8 | 29 | 25.3 | 19.3 | 75 | 188 |

JavaScript's own copies of the data come on top.

## Running it

```sh
cargo test --test native -- --nocapture
cargo install wasm-bindgen-cli --version 0.2.131 --locked --root tools
npm install && ./build.sh
npx wrangler dev --local --port 8799          # in another terminal
cargo run --example expected 64000 > expected.json && node compare.mjs expected.json
node memory.mjs 10000 4
```
