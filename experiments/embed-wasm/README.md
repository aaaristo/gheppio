# Search by meaning, step 1: do Tantivy and the model fit in one Worker?

Throwaway code, run on 2026-12-29 on a Mac, in Node and in Cloudflare's local runtime. Nothing ran on
Cloudflare itself. Segments and made-up documents are those of [step 0](../tantivy-wasm/README.md); the
model is multilingual-e5-small-1, the long passages are 350 words of `DESIGN.md`.

**Yes, with two rules:** keep 16,000 words in memory instead of 64,000, and never hold the model while
building or merging a segment.

| Worker | Bytes | Gzipped |
|---|---|---|
| Tantivy | 2,993,963 | 978,607 |
| Tantivy and the model's code | 3,055,000 | 1,003,465 |

## Peak WebAssembly memory (MB), one thing at a time

| Work | No model | 0 words | 16,000 words | 64,000 words |
|---|---|---|---|---|
| Embed a query | | 33 | 39 | 57 |
| Embed passages of 512 tokens | | 39 | 44 | 62 |
| Four searches, one after the other, 8 segments of 15 MB | 22 | 53 | 59 | 77 |
| Build a segment of 6 MB, model kept | 44 | 75 | 81 | 99 |
| Build a segment of 6 MB, model dropped first | 44 | 47 | 44 | 62 |
| Merge to 16 MB, model kept | 53 | 84 | 90 | 108 |
| Merge to 16 MB, model dropped first | 53 | 50 | 51 | 57 |

Memory that was freed is used again, but WebAssembly never gives it back, and fragments: a model loaded
after building a segment took 77 MB with 16,000 words.

## In the local Workers runtime, several requests in one Worker (MB)

| Requests | No model | 16,000 words | 64,000 words |
|---|---|---|---|
| Search with a query vector, 120 MB of segments | 15 | 52 | 70 |
| 5 of them at once | 42 | 79-92 | 110 |
| 2 searches during a merge | 53 | 66-90 | 84 |
| 2 searches during 2 merges | 53 | 90-119 | 108 |
| Passage, drop the model, merge, query | | 85 | 113 |

The order in which parts arrive changes the result from run to run. JavaScript's own copies come on top:
up to 16 MB while the model loads in four parts of 4 MB at once. So the worst case is close to the limit
of 128 MB, or over it.

## Computing time, on this Mac

- A query of 14 tokens: about 30 ms. A passage of 512 tokens: 1.6 to 2.6 s, the first one slowest.
- Loading the model from the local bucket: 40 to 110 ms. On Cloudflare it was 1 to 2 s.
- Words read from the bucket: with 16,000 in memory none for the query, 66 to 117 for a long passage. With 0
  in memory the query already needs 14.
- Comparing a vector with 100,000 others of 8-bit numbers, in memory: 3 ms. Reading them (39 MB) will take
  far longer than comparing.

## Running it

`./build.sh`, then `node measure.mjs MODEL.rnem` and `node local.mjs MODEL.rnem`. They need `npm install` and
the tools of `../tantivy-wasm`.
