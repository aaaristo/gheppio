# Gheppio design

Status: draft, 2026-12-29. Steps 0 to 2 of the plan and the version numbers of step 3 exist (section 14),
tested locally. The sizes marked "to measure" are starting guesses.

## 1. Summary

Gheppio is a full-text search service for other Rondine apps. They send it JSON documents over HTTP
and search them by words, phrases and filters. The index lives in object storage as read-only files, and
functions read only the parts each search needs. Nothing runs between requests.

It is a [Rondine](https://github.com/aaaristo/rondine) app, so the same code runs on AWS, Azure,
Google Cloud, Cloudflare or locally, using each cloud's own serverless services.

**No cloud-specific code.** Gheppio never names or detects a cloud. If one of them needs special
treatment, that belongs in Rondine, behind an interface that works on all of them (section 10).

**For whom:** developers who need better search than a database offers, for small and medium
collections, without running or paying for a search cluster.

### Goals

1. An accepted document is never lost, and becomes searchable within seconds.
2. A search sees one consistent version of the index, even while it is being updated.
3. The same index version and query give the same results in the same order on every cloud, except
   that hits with almost equal scores may swap places (section 6).
4. No compute cost while idle. Only storage is paid for.
5. Everything can be tested locally, without a cloud account.

### Not in the first version

- Access from browsers, or from anything else that isn't a Rondine app (section 9)
- Search-as-you-type speed. Object storage is too slow for a guaranteed few milliseconds.
- Analytics and aggregations over large result sets
- Vector search (section 12)
- One index shared by several clouds (section 11)
- Very large indexes. The first target is 1 GB of index files per index (to measure), and about 120 MB
  on Cloudflare for now, because cold searches of more are slow there (section 14).

## 2. Concepts

| Term | Meaning |
|---|---|
| **Index** | A named collection with a schema, such as `notes` |
| **Document** | A JSON object with an `id`. Sending the same `id` again replaces it |
| **Passage** | A document that is one part of a larger one, named by its `parent` field (section 5) |
| **Batch** | Documents accepted by one request, waiting to be indexed. Has a sequence number |
| **Segment** | A read-only index file holding some of the documents |
| **Manifest** | One table document per index listing its current segments. This *is* the index version |

## 3. What it looks like

```http
PUT /indexes/notes
{ "fields": {
    "title": { "type": "text", "boost": 2, "stored": true },
    "body":  { "type": "text" },
    "owner": { "type": "keyword" },
    "created": { "type": "date" } } }

POST /indexes/notes/documents
{ "put": [{ "id": "n1", "title": "Kestrels", "body": "They hover while hunting" }],
  "delete": ["n0"] }
→ 202 { "sequence": 418 }

POST /indexes/notes/search
{ "query": "hover hunting", "filter": { "owner": "ada" }, "limit": 10, "at_least": 418 }
→ 200 { "sequence": 418, "hits": [{ "id": "n1", "score": 3.1, "title": "Kestrels" }] }
```

- `query` accepts words, `"phrases"`, `prefix*`, `-excluded` and `field:word`. Any text is a valid
  query. A document matches if it contains at least one of the words; more and rarer words rank it
  higher. Words without a field are looked up in all text fields. An empty query matches everything.
- `filter` compares whole values of keyword and date fields, `id` and `parent`.
- Unknown fields, in the schema's options or in documents, are refused with `400` and never ignored.
- `at_least` is for reading your own writes: the search waits a few seconds for that batch to be
  indexed, then answers `409` if it still isn't.
- A repeated `rondine-call-id` header returns the first call's `sequence` and changes nothing (section 5).
- `version` is a reserved, optional document field: a whole number that grows with each change. An older
  or equal version than the stored one is ignored. A delete can have one too, as
  `{ "id": "n0", "version": 8 }` instead of `"n0"` (section 5).
- `parent` is a reserved, optional document field: the id of the larger document this one is part of.
- One request can have at most 1,000 documents and deletes together (to measure), and 6 MB, which is
  Rondine's limit. More are refused with `413`, because indexing looks each one up in every segment.
- A document can have at most 1 MB of text (to measure). A larger one is refused with `413` and a
  message that points to passages. Nothing from that request is accepted.

## 4. Storage

One Rondine table and one bucket. Everything about an index shares a table partition, so changes to
it can be atomic.

| Where | Key | Content |
|---|---|---|
| Table | `{index}` / `manifest` | Schema, segment list, `applied` (last indexed sequence), batches set aside, the `removed` file, format version |
| Table | `{index}` / `counter` | Last sequence number given out |
| Table | `{index}` / `batch#{sequence}` | Pointer to a batch file |
| Table | `{index}` / `trial` | How often indexing the next batch was tried (section 5) |
| Table | `{index}` / `retired#{id}` | Files that one manifest replacement stopped listing (section 7) |
| Table | `{index}` / `call#{id}` | Sequence number given to a call from another app, kept for an hour |
| Bucket | `{index}/batches/{id}` | Documents waiting to be indexed |
| Bucket | `{index}/segments/{id}` | One segment, never modified |
| Bucket | `{index}/deletes/{id}` | Which documents of a segment are no longer valid |
| Bucket | `{index}/removed/{id}` | Deletes that had a version, for a day (section 5) |

**The manifest is one document** because Rondine batches are limited to 25 operations and documents to
400 KB. Replacing one document is always atomic, however many segments change, and a search needs
only one table read to get a consistent view. Each segment's entry includes
the size of its file and footer. At about 200 bytes per segment, it has room for far
more segments than a search should ever open.

**One file per segment.** Tantivy writes several files per segment. We pack them into one, with a
footer that says where each part is, plus the parts every search needs: the word
dictionary and the start of each field's index. In step 0 this halved the rounds of a cold search. The
manifest stores the footer's length, so one request fetches exactly the footer.

## 5. Adding documents

**Accepting (in the request):**

1. Check the schema and the sizes.
2. Write the documents to a batch file in the bucket.
3. In one table batch: increase `counter` and insert `batch#{sequence}`.
4. Answer `202` with the sequence.

The document is accepted at step 3. A crash before that leaves only an unused file, which clean-up
removes. Queue messages are limited to 64 KB, so they never carry documents.

**Repeated calls.** Rondine apps can call each other, and `.send_later()` may deliver a call twice. A
late copy, accepted as a new batch, could replace newer documents with older ones. Rondine gives every
attempt the same `rondine-call-id`, so step 3 also stores that id, and a repeat gets the first answer.
This doesn't put *different* calls in order: when one fails, a later one can overtake it.

**Version numbers** solve that. A change with a `version` is ignored if the stored document has the same
or a higher one. The indexer decides, because it applies changes one after the other; the request has
already been answered with `202` by then, so the caller isn't told.

- Without a version, the last change to arrive wins, and the stored version is forgotten. An app should
  therefore send versions with all changes to a document, or with none.
- Any growing number works: a counter kept with the document, or the time of the change if no two
  changes share it. Two different changes with the same number are treated as one.
- A deleted document leaves nothing to compare with, so deletes with a version are remembered for a
  day, in one file per index that the manifest names. It holds up to 4 MB of `id`s; beyond that, the
  oldest are forgotten early. A change that arrives even later can bring a document back.
- The version is a column of its own in each segment. Indexing reads it only when a change with a version
  meets a document that exists; searches never do.

**Indexing (in the background):** the table's change handler sees the new batch and queues an
"index this" message. The handler of that message:

1. Reads the manifest and the batches after `applied`, in order, up to a size limit.
2. Finds the current versions of those `id`s in existing segments and drops outdated changes. When an
   `id` occurs twice, the newest change wins.
3. Builds one segment from the rest and writes new `deletes` files for what it replaces.
4. Uploads the files, then, in one table batch, notes the files that are no longer listed and replaces the manifest **only if it hasn't changed** since step 1.

If two handlers work at once, one manifest replacement fails and that handler starts again. It leaves
its file for clean-up instead of deleting it: after an unclear network error, a replacement that seems
to have failed may have succeeded. The conditional replace makes this correct. A short lease on the index can be added to avoid
wasted work, but nothing depends on it. A repeated message finds nothing after `applied` and stops.

**A lost message must not strand a batch.** A schedule looks for indexes with old waiting batches and
queues them again.

**A batch that always fails must not stop the ones behind it.** Batches are checked when accepted, so
this should only happen through a bug, a damaged file or too little memory. The number of tries is
written before the work starts, so that runs killed halfway count too. Tries less than 30 seconds
apart count once, because several handlers often start on the same batch. After three tries the batch is
indexed alone; after six it is set aside: indexing continues without it, its file is kept, and
`GET /indexes/{index}` reports it. A bucket that can't be reached doesn't count as a try.

**Cost of replacing documents.** Step 2 looks up every incoming `id` in every segment, so each run
reads all footers, four segments at a time. That is slow for many small batches into a large index.
Two improvements are planned: a small filter that rules out most segments without reading their
footer, and a setting to skip this step for indexes that only ever add documents.

**Write rate.** Every accepted batch updates the same `counter` document. Firestore's guidance has
long been about one sustained write per second to a single document (check the current figure), so
clients should send documents in groups. If that's too slow, an index can later be split into
shards, each with its own partition.

### Large documents

A document is held in memory while it is indexed and can't be split across segments, so its size must
be limited. Larger texts are split into **passages**, such as sections or pages. Each passage is an
ordinary document with its own `id` and the same `parent`:

```json
{ "id": "book7#12", "parent": "book7", "title": "Migration", "body": "..." }
```

The size of the whole text is then limited only by the size of the index. Results also improve: a
hit points to a passage, not to a whole book.

| When | What |
|---|---|
| First version | The size limit. `parent` is indexed as a keyword from the start, so later steps need no rebuild. Applications split texts themselves and can filter by `parent` |
| Next | Search results grouped by `parent`, each with its best passage. Delete all passages of a `parent` |
| Later | Upload a very large text straight to the bucket, and Gheppio splits it in the background |

**What splitting costs.** Words in different passages don't match together, and a phrase across a
boundary is missed unless passages overlap a little.

**The background split must stay atomic.** One text can fill several segments and take several
function runs. Its segments are listed in the manifest together, in one replacement that also retires
the old passages, so a search never sees half a document. Until then, a table row must refer to the
unfinished files, or clean-up would delete them as abandoned (section 7).

## 6. Searching

1. Read the manifest. This fixes the version for the whole search.
2. Fetch the segment footers. They never change, so each running instance keeps them in memory.
3. Run the query on the blocks already in memory. If any are missing, fetch them in parallel and run
   it again, until nothing is missing.
4. Combine the best results of all segments.
5. Fetch stored fields for the final hits only.

**Run, fetch what's missing, run again.** Tantivy reads files with ordinary blocking calls, while
Rondine's buckets are asynchronous and a Cloudflare Worker can't block. So Tantivy reads only from a
**block cache** in memory. A missing block stops that segment's run and is noted; the fetch happens
outside Tantivy. Some reads depend on earlier ones (the term dictionary says where the matches are),
so a cold search needs several rounds. To keep them few, we fetch the parts we can predict before the
first run. Blocks used by a search stay in memory until it ends, so every round makes progress.

**Later: segments in groups.** Today all segments of an index are searched together, so memory grows
with their number. Searching a few at a time and keeping only the best hits would limit it, at the
cost of more rounds.

The cache is a small interface, the same on every cloud. The first version keeps blocks in memory. A
cache that survives between requests can be added behind it without changing the search code or the
file format. Quickwit also separates fetching from computing, and Tantivy has a `quickwit` feature
with asynchronous reads that may help.

**Ranking** is BM25 with word statistics from all segments, so results don't depend on how documents
happen to be split up. Deleted documents still count in the statistics until a merge removes them.
Equal scores are ordered by `id`, wherever the documents are stored. When documents tie for the last
place in a segment, the search reads its list of `id`s to choose the first ones.

Scores can differ in the last digit between platforms, because BM25 uses a logarithm that each
platform's maths library rounds slightly differently. Two clouds with the same documents can also
have merged at different times, which changes the statistics while deleted documents still count.

**Limits per search** (to measure): 100 results, 10 terms, 1,000 matches for one `prefix*`, and a byte
budget. A search that exceeds the budget fails with a clear error and never returns partial results
silently.

## 7. Merging and clean-up

Many small segments make searches slow, so background work merges them, with the same conditional
manifest replacement as indexing. If the manifest changed meanwhile, a merge is still kept when its
input segments are all still listed. Documents deleted while it ran are looked up in the inputs' new
`deletes` files and marked in the merged segment, so constant updates can't starve merging.

- **What is merged.** Four or more segments of similar size, up to 16 at once. Sizes are grouped in
  steps of four, starting at 256 KB, so a document is copied only a few times. A segment is rewritten
  on its own once more than a third of its documents are deleted.

- **Size cap.** Rondine uploads a file from memory, and Cloudflare Workers have 128 MB. In step 0,
  merging and packing a 16 MB segment took 46 MB, and a 28 MB one 99 MB, without JavaScript's own
  copies. The first cap is 16 MB per segment (to measure on Cloudflare), so a 1 GB index has about 64
  segments. Packing must write in pieces instead of copying the whole segment.
- **Merge early.** In step 0, merging 32 small segments into 4 cut the storage requests of a typical
  search from 120-163 to 39-44.
- **Retired files.** When a manifest replacement stops listing a segment or `deletes` file, the same
  table batch adds a `retired#` row with its path. Clean-up runs hourly and deletes the file once the
  row is an hour old, then the row. Rows are used because the list could outgrow the manifest. The hour counts from when the file was unlisted, not from when
  it was created, so searches that started on an older version can finish.
- **Indexed batches.** Once the manifest's `applied` covers a batch, its `batch#` row is removed.
  Clean-up removes any such rows left behind by a crash.
- **Abandoned files.** Clean-up also deletes files left by crashes and lost races: those at least an
  hour old that neither the manifest nor a `batch#` or `retired#` row refers to. It lists the files
  first, then reads the manifest, the rows and the manifest again, so a file that comes into use or
  moves from one to the other in between is kept. A
  waiting batch is never deleted, however long indexing has been stalled.

## 8. Text processing

Text is split at Unicode word boundaries, lowercased and stripped of accents. Language-specific word
endings (*hunt*, *hunting*) are optional per field, because the wrong language makes results worse.

The schema stores the version of these rules. Queries must use the rules the index was built with, so
a new version means rebuilding the index and then switching to it.

Languages written without spaces, such as Chinese and Japanese, need a dictionary that may be too
large for a Worker. They aren't in the first version.

## 9. Security

- **Gheppio is always a private app** (`Env::new().private()`). The cloud lets in only the apps that
  have permission to call it, on every target, so there are no API keys. Gheppio itself checks nothing:
  a deployment without `.private()` would be open to everyone. `crates/gheppio-deploy` sets it for all
  clouds, and a test fails if one is left out.
- **Every app that may call can do everything**, on every index, because Rondine doesn't say which app is
  calling. Apps that must not see each other's data need a Gheppio deployment each.
- **The calling app decides what its users may see.** It adds the filter, such as `owner = ada`, and
  never passes on a search request from a browser unchanged.
- Queries and documents are never logged. They can contain personal data.
- Deleted text stays in old files until a merge and clean-up. An admin action forces both, for
  deletion requests with a legal deadline.

## 10. What Rondine needs first

| Gap | Why | Until then |
|---|---|---|
| A real deployment on each cloud | Never done yet | Local only |
| A portable time limit for message handlers | Merges must know how long they have | Small merges |
| Uploading a file in parts | Segments larger than memory | 16 MB cap |
| Reading many ranges at once (`get_ranges`), if possible from a cache for files that never change | Cloudflare allows 6 storage requests at a time, so many small reads are slow there | Many `get_range` calls; about 120 MB per index on Cloudflare |
| Building Tantivy's random-number dependencies for WebAssembly | `getrandom` and `uuid` need a compiler flag and a feature that only the final build can set | Checked by hand |
| Deploying a saved build (`--artifact`) | Users want a tested release | Build from source |

Also to check: that reading a batch right after its change event always finds it on every cloud, and
that an app may keep a cache in memory between requests.

## 11. More than one cloud

At first, "multi-cloud" means the same service can run on any cloud. Each deployment has its own
index, and an application that wants two sends its documents to both.

Copying is a natural next step. Segments never change, so a second cloud can copy the files and then
the manifest, in that order, and always has a complete version. One deployment accepts writes and the
others only search. This needs copying between clouds, which Rondine doesn't have yet.

## 12. Later: vector search

Vectors could be stored in the same segments and combined with text ranking. Creating them needs a
model, so it depends on the model bindings planned for Stormo. Stormo's memory search would be a
natural first user.

## 13. Testing

- **Compare with plain Tantivy.** Random documents, updates and queries must give the same hits as one
  ordinary in-memory Tantivy index.
- **Crash everywhere.** Stop the indexer after every step and restart: no document lost or doubled.
- **Races.** Two indexers and a merge at once, always ending in a valid manifest.
- **Same results everywhere.** One set of documents and queries runs on every target,
  allowing for the last digit of scores.
- **Measurements.** Requests, bytes, time and memory per search, for 1, 8, 32 and 64 segments.

## 14. Plan

| Step | Result | Done when |
|---|---|---|
| **0. Experiment** | Tantivy segments built, merged and searched by partial reads from a bucket | Works locally **and** in a plain Cloudflare Worker within 128 MB |
| 1. Core | Add documents, index, search, locally | Comparison and crash tests pass |
| 2. Updates | Replace, delete, merge, clean up | Race tests pass |
| 3. Service | Version numbers for documents, limits | Another app can use it with `.send_later()`, in any order |
| 4. Clouds | A deploy crate that is always private. AWS first, then Cloudflare, Azure and Google Cloud | Same results on each, costs measured |

**Step 0 checks**, in a plain Worker, with an unpatched Tantivy first:

1. Compile Tantivy to WebAssembly and search one segment through the block cache.
2. Build a segment without threads.
3. Merge segments, and find the largest result that fits in memory.
4. Search 32 segments, cold and warm, counting rounds, requests, bytes and time.

If only merging fails, lower the segment size cap. If only check 4 is too slow, see section 15.

**Result so far (2026-12-28):** all four work with unpatched Tantivy 0.27 in Cloudflare's local
runtime; see [`experiments/tantivy-wasm`](experiments/tantivy-wasm/README.md). On Cloudflare itself
(paid plan) results match too, and building and merging 16 MB segments fits. Cold searches are the
problem: 0.5 to 1.9 s for 8 segments of 15 MB, but 2.6 to 12 s for 64, using more than 128 MB. Warm ones
take 0.1 to 0.2 s, up to 1.2 s for phrases. The way forward is `get_ranges` in Rondine (section 10).
Until then we recommend at most about 120 MB per index there.

**Step 1 (2026-12-28):** done locally. The comparison and crash tests pass, and the crate compiles for
WebAssembly, but it has not run on any cloud.

**Step 2 (2026-12-28):** done locally. Tests stop the work at every step, and run indexers, merges and
clean-up at the same time with random changes. Still to measure: merges near the 16 MB cap and
replacing documents in large indexes, on each cloud.

**Step 3:** version numbers are done locally (2026-12-29). Random changes, late, repeated and without a
version, must end like a simple model that applies them one by one. A request is limited to 1,000 changes.
Still to do, once a real cloud has been measured: refusing changes when too many wait, and warning before
an index gets too large to search.

**Step 4:** the deploy crate describes AWS (2026-12-29). Nothing has been deployed.

**Step 0 decides the design.** If Tantivy can't run in a Worker, the choices are:

1. index and search with a simpler format of our own, which is more work and has fewer features;
2. leave Cloudflare out at first, giving up one of Rondine's promises.

## 15. Risks

| Risk | Response |
|---|---|
| Tantivy doesn't officially support WebAssembly (#541 is still open), so an upgrade could break it | It works unpatched in step 0. Pin the version and run the Worker tests on every upgrade |
| Too slow because of many storage requests | One file per segment, cached footers, fewer segments |
| Still too slow on Cloudflare, where memory is small | Rondine could offer a cache that survives between requests, in a Durable Object there. Doesn't help with the 128 MB limit or WebAssembly |
| Cold searches of large indexes are too slow on Cloudflare: 6 connections and 128 MB per Worker | `get_ranges` in Rondine, and a smaller size target there until then. Splitting a search over several Workers doesn't help: they share the 6 connections of the first request |
| A plain Worker on Cloudflare's free plan can't index | Ask for the paid plan. Indexing in a Durable Object may work on the free one (not tried) |
| Many tiny segments from frequent small writes | Index waiting batches together; merge early |
| Tantivy changes its file format | Pin the version; store it in the manifest; test upgrades |
| Storage request charges exceed the savings on busy indexes | Measure; publish the point where a server is cheaper |

## 16. Open questions

1. Is Gheppio only a service, or also a library that a Rondine app can include and call directly?
   Calls between apps make the service easy to use from other apps, so a library
   is less needed.
2. What is the first real use: Stormo's memory, documentation search, or something else?
3. Which languages matter first?
