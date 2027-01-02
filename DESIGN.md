# Gheppio design

Status: draft, 2026-12-29. Steps 0 to 2 of the plan and the version numbers of step 3 exist (section 14),
tested locally, on AWS and on Cloudflare, and so is search by meaning (section 12). The sizes marked "to measure" are starting guesses.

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
4. Next to no compute cost while idle: only a short check every 5 minutes. Otherwise only storage is paid for.
5. Everything can be tested locally, without a cloud account.

### Not in the first version

- Access from browsers, or from anything else that isn't a Rondine app (section 9)
- Search-as-you-type speed. Object storage is too slow for a guaranteed few milliseconds.
- Analytics and aggregations over large result sets
- One index shared by several clouds (section 11)
- Very large indexes. The first target is 1 GB of index files per index, and section 17 is the plan for more. AWS was
  measured up to 400 MB (section 14). On Cloudflare we recommend at most about 120 MB for now, because cold
  searches of more are slow there.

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

DELETE /indexes/notes
→ 204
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
| Table | `{index}` / `deleted#{id}`, `deleted-by#{call}` | An index that was deleted, and the call that did it (section 7) |
| Table | `{index}` / `{id}/counter` | Last sequence number given out |
| Table | `{index}` / `{id}/batch#{sequence}` | Pointer to a batch file |
| Table | `{index}` / `{id}/trial` | How often indexing the next batch was tried (section 5) |
| Table | `{index}` / `{id}/indexing` | Which handler indexes, and until when (section 5) |
| Table | `{index}` / `{id}/embedding#{share}` | The same for making vectors (section 12) |
| Table | `{index}` / `{id}/retired#{file}` | Files that one manifest replacement stopped listing (section 7) |
| Table | `{index}` / `{id}/call#{call}` | Sequence number given to a call from another app, kept for an hour |
| Bucket | `{index}/{id}/batches/{file}` | Documents waiting to be indexed |
| Bucket | `{index}/{id}/segments/{file}` | One segment, never modified |
| Bucket | `{index}/{id}/deletes/{file}` | Which documents of one or more segments are no longer valid |
| Bucket | `{index}/{id}/removed/{file}` | Deletes that had a version, for a day (section 5) |

`{id}` is what an index gets when it is created, so that two indexes with the same name share nothing but the manifest row
(section 7).

**The manifest is one document** because Rondine batches are limited to 100 operations and documents to
400 KB. Replacing one document is always atomic, however many segments change, and a search needs
only one table read to get a consistent view. Each segment's entry includes
the size of its file and footer. At about 200 bytes per segment, it has room for far
more segments than a search should ever open.

**One file per segment.** Tantivy writes several files per segment. We pack them into one, with a
footer that says where each part is, plus the parts every search needs to open it: the start of each field's
index and word dictionary. The dictionaries themselves are read in blocks (Tantivy's `quickwit` feature), so the
footer has about 8 KB for a segment of 10 MB. The file also stores the order of its `id`s, which decides
between equal scores. The manifest stores the footer's length, so one request fetches exactly the footer.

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
3. Builds one segment from the rest and writes one new `deletes` file for what it replaces.
4. Uploads the files, then, in one table batch, notes the files that are no longer listed and replaces the manifest **only if it hasn't changed** since step 1.

If two handlers work at once, one manifest replacement fails and that handler starts again. It leaves
its file for clean-up instead of deleting it: after an unclear network error, a replacement that seems
to have failed may have succeeded. The conditional replace makes this correct. A repeated message finds
nothing after `applied` and stops.

**One handler at a time.** Correct isn't cheap: on AWS, about seven handlers did the same work under a steady load
(section 14). So a handler first takes the row `indexing` for two minutes, and renews it as it goes. Others leave
at once. A message that is delivered again has the same chain id and gets back in. Before it stops, the handler
deletes the row and compares `counter` with `applied` once more, because the message of a batch that came at the last
moment may have found the row. If a handler dies, its hold ends and the schedule below starts another. Nothing but
the amount of work depends on the row.

**A lost message must not strand a batch.** A schedule looks for indexes with old waiting batches and
queues them again.

**A batch that always fails must not stop the ones behind it.** Batches are checked when accepted, so
this should only happen through a bug, a damaged file or too little memory. The number of tries is
written before the work starts, so that runs killed halfway count too. Tries less than 30 seconds
apart count once, because a message can be delivered several times in a row. After three tries the batch is
indexed alone; after six it is set aside: indexing continues without it, its file is kept, and
`GET /indexes/{index}` reports it. A bucket that can't be reached doesn't count as a try.

**Cost of replacing documents.** Step 2 looks for every incoming `id` in every segment, so each run
reads parts of all `id` dictionaries, 16 segments at a time. The `id`s of the run and those of a dictionary are both sorted, so
one pass over the dictionary finds them all. Only a run with few `id`s looks them up one by one. If this becomes too slow, a small
filter per segment could rule out most of them without reading their dictionary (section 17).

**Write rate.** Every accepted batch updates the same `counter` document. Firestore's guidance has
long been about one sustained write per second to a single document (check the current figure), so
clients should send documents in groups. If that's too slow, documents can later be divided by `id`, each share with
its own partition (section 17).

### Limits

Status: postponed 2026-12-30, not built. Checked while accepting, before anything is stored.

**Too much is waiting.** An index accepts no more changes while 100 MB or 2,000 batches wait to be indexed (to
measure). Indexing handled about 1 MB per second in the tests, so that is about two minutes of work.

- The answer is `429` and says how much is waiting. The same request can be sent again later. Deletes are
  refused, too, since they wait in the same line.
- `counter` gets the total bytes ever accepted next to the last sequence, and the manifest the total bytes applied. The
  difference is what waits. Accepting reads both rows already and replaces `counter` only if it hasn't changed, so the
  limit costs no extra read and holds when many requests come at once.
- `.send_later()` gives up after five attempts, on AWS after about 2.5 minutes. An app that loads a lot should
  therefore wait for each answer.
- Texts waiting for the model don't count. They can take hours, their documents are already found by words, and
  `GET` reports them.

**The index is too large.** Planned with splitting the work on large indexes, which moves this limit much further away (section 17).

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
with their number. Section 17 divides them into groups, searched by several functions at the same time.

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

**Limits per search** (to measure): 100 results, 20 words, 1,000 matches for one `prefix*`, and a byte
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

### Deleting an index

Status: works on AWS and Cloudflare since 2026-12-30. On both, an index of 100 MB was deleted while documents were added and
searches ran, and created again at once with other fields. The call took 0.1 s on AWS and 0.7 s on Cloudflare, nothing of the
old index was found in the new one, and all files of the old one were gone when checked a few minutes later.

```http
DELETE /indexes/notes
→ 204
```

The index is gone when this returns: searches answer `404`, and the name can be used again at once, for example with
other fields. Its files and rows are deleted in the background.

**The danger is work that is still running.** Indexing, merging and embedding can take minutes. They must neither bring the
index back nor touch a new one with the same name. So each index gets an id of its own when it is created:

- The manifest stores it. All other rows are named `{id}/...`, such as `{id}/batch#{sequence}`, and all files are in
  `{index}/{id}/`. Messages carry it too. Two indexes with the same name therefore share nothing but the manifest row.
- Work for the old index can't replace the manifest: that needs the version it read, which no longer exists. A message
  that finds another id in the manifest, or no manifest, stops and counts as done, so it isn't tried again.
- A batch for the old index can't be accepted: that needs the old `counter` row, which is gone. The request answers `404`,
  even if a new index has taken the name, because its documents were checked against the old fields.

**In the request,** one table batch deletes the manifest and the `counter`, and inserts a row `deleted#{id}`. The insert fails if
that row exists, so a slow second request can't delete a new index by mistake.

**In the background,** the change handler sees the row and queues a `delete-index` message. Its handler deletes the files in
`{index}/{id}/` and then the rows `{id}/...`, up to 500 per run, then sends itself on until nothing is left.

**An hour later,** the hourly clean-up looks once more, because a run that was busy during the deletion may have uploaded a file
after that. No run lasts longer than 15 minutes. If nothing is left, it removes `deleted#{id}`. It also does the whole
work if a message got lost.

- **Repeated calls.** The same table batch inserts `deleted-by#{call}` with the `rondine-call-id`, which goes away together with
  `deleted#{id}`. A repeat until then gets `204` again and deletes nothing, even if a new index has the name. Without that header, deleting an index that doesn't exist answers `404`.
- **Running searches** may find that a file is gone, and then answer `404`. Nobody waits for them, because whoever deletes an index
  wants its data gone.
- **When the data is really gone:** usually within a minute, for large indexes a few minutes, and at most about two hours after
  a crash or lost message. The cloud's own backups, if switched on, keep it longer. Rondine keeps the names of
  deleted rows for a week, without their content.
- **Every app that may call can delete every index** (section 9), and there is no way back. A way to recover would keep data
  that someone asked to delete.

**This changed the layout,** so all indexes have format 5 and older ones must be created again. Deleting ignores the
format and needs only the id, so that a later Gheppio can get rid of an index it can no longer read.

**Not planned:** emptying an index. Deleting it and creating it again does the same.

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
| A real deployment on each cloud | AWS works, the others were never tried | Local and AWS |
| A portable limit for the time and computing of message handlers | Merges and embedding must know how long they have | Small merges, a few texts per run |
| A fan-out: running a handler for many inputs at the same time | Large indexes (section 17). On Cloudflare only Durable Objects do this | One function searches the whole index |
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

## 12. Search by meaning

Status: works locally, on AWS and on Cloudflare since 2026-12-30 (section 14). Numbers marked "to measure" are starting guesses.

A text model turns each document into a **vector**, 384 numbers that stand for its meaning. Texts with a
similar meaning have similar vectors, even without a word in common or in different languages. It is an
optional part of an index: an index that doesn't ask for it never loads the model and works as before.

### What it looks like

```http
PUT /indexes/notes
{ "fields": { "title": { "type": "text", "stored": true }, "body": { "type": "text" } },
  "meaning": { "fields": ["title", "body"] } }

POST /indexes/notes/search
{ "query": "birds that stay still in the air", "match": "both", "limit": 10 }
→ 200 { "sequence": 418, "without_vector": 12, "hits": [ ... ] }
```

- **`meaning.fields`** are text fields. Their texts are joined in this order, one per line, into the text
  that the model reads. A document gets one vector.
- **`match`** is `words` (the default, as today), `meaning` or `both`. An index without `meaning` answers
  `400` to the last two.
- **`filter` applies to all three**, before comparing vectors, so the best hits among the documents that
  match are found, and never fewer than exist.
- **`-excluded` words also exclude documents by meaning.** The model gets the rest of the query as plain
  text, without quotes, `*` and field names. Clauses on keyword and date fields apply to words only. If
  nothing is left for the model, `meaning` answers `400` and `both` searches by words. The limit of 20 words
  doesn't apply to `meaning`.
- **`without_vector`** counts documents that can't be found by meaning yet. `at_least` waits for words only.
- **There is always a nearest document.** A search by meaning returns hits even if nothing fits, and no fixed
  score separates good from bad ones: unrelated texts still get about 0.7.
- `meaning` is chosen when an index is created, like its fields. Adding it later means a new index, because
  Gheppio doesn't keep texts that aren't `stored`.

**Combining words and meaning.** BM25 scores and similarities can't be added, so only the ranks count
(reciprocal rank fusion): a document gets `1 / (60 + rank)` from each of the two lists, 100 long, that it is in.
With `both`, `score` is that sum; with `meaning`, it is the similarity. Equal scores are ordered by `id`.

### The model

`multilingual-e5-small-1` in the crate `gheppio-embed`: about 100 languages, the same bits on every cloud. The
schema stores its name. Vectors of different models are never mixed, so a new model means a new index. A
hosted model could later be another choice, marked as not portable.

It reads 512 tokens, about 350 English words, and ignores the rest. **Longer texts need passages**
(section 5). `GET /indexes/{index}` reports how many documents were cut.

**Getting it into the bucket.** The model is a public file of 125 MB that never changes. Creating the first
index with `meaning` queues 30 messages, one per part of 4 MB. Each fetches its range with `ctx.fetch`, compares it
with a SHA-256 in Gheppio's source and stores it as `.models/{model}/{part}`, a name no index can have. A part that
exists isn't fetched again. This stays within Rondine's limits: 20 MB per answer, and uploads from memory.
The server supports ranges, tried from a laptop; from a cloud it is to be checked. A deployment without internet
access can upload the parts by hand. Until the parts are there, documents wait for their vectors, and searches
by meaning answer `503`.

**Memory** (step 1, [`experiments/embed-wasm`](experiments/embed-wasm/README.md)). Both fit in a Worker's 128 MB
if these rules are kept, on every cloud alike:

1. Only the 16,000 most frequent words stay in memory: 34 MB, the first 9 parts. Rarer ones are read by range.
2. The model is dropped before a segment is built or merged. No embedding starts while that runs.
3. A request never waits for a load that another one started, because Workers forbid it. Requests share one buffer,
   and each fetches the parts still missing, two at a time.

### Storage

| Where | Key | Content |
|---|---|---|
| Bucket | `{index}/{id}/texts/{file}` | Texts of a segment that wait for vectors, by document number |
| Bucket | `{index}/{id}/vectors/{file}` | Vectors for documents of one segment |
| Bucket | `.models/{model}/{part}` | The model |

A segment's entry in the manifest gets the ids and counts of its `texts` file and `vectors` files. Like all files
they never change, and are retired and cleaned up in the same way (section 7).

**Vectors are not inside the segment file**, because the segment is finished long before they are. A `vectors`
file has a row per document, with its number, a scale and the vector in 8-bit numbers (392 bytes), and at the end
a hash of each text, which most searches don't read. One file can serve several segments. 100,000 passages take
about 41 MB.

| Event | What happens to vectors |
|---|---|
| Delete, replace | Nothing. The segment's `deletes` file hides the document in both kinds of search |
| Older `version` | Dropped while indexing, before anything is embedded |
| Replaced, same text | The old vector is copied. Indexing compares the hashes when it finds the old document |
| Merge | Vectors and waiting texts are copied with their new document numbers. Nothing is embedded again |

### Making the vectors

1. **Indexing** works as before, and documents are searchable by words within seconds. The same run copies
   the vectors of unchanged texts and writes the others to the segment's `texts` file, the first 8 KB of each.
2. The texts are divided into four shares (to measure) by their hash, and it queues an `embed-texts` message for each
   share that got some. A row `embedding#{share}` says which chain of messages works on a share, for 5 minutes after
   each run. Others leave it alone, so that nothing is embedded twice. Before giving the share up, a chain
   looks once more for texts that arrived at the last moment.
3. A run embeds up to 2,500 tokens, about five long passages, and writes them to a `vectors` file. The limit is in
   tokens because a Worker's clock stands still while it computes, and a run may use 30 seconds there. Cloudflare
   can deliver the messages of all four shares in one run, which then share those 30 seconds. So only one share at a
   time works in a process; the other messages come back 5 seconds later, perhaps in another process.
4. It replaces the manifest if it hasn't changed. Otherwise it reads it again and looks for its texts, by hash,
   in the segments that still wait. So a merge in between costs no work.
5. When a segment has more than eight `vectors` files, they become one. When no text waits, `texts` is
   retired. If more is waiting, the run queues the next one.

**No document can be lost**, because it is in the index before the model sees it:

- A crash or lost message leaves the text waiting. The hourly clean-up queues it again, and asks for missing parts of
  the model.
- Tries are counted before the work starts, as for batches. After three, texts are embedded one at a time. After six,
  a text is set aside: found by words only, and reported by `GET /indexes/{index}`.
- A bucket that can't be reached, or a model that hasn't arrived, doesn't count as a try.

**Expect it to be slow.** A long passage took about 1.7 s on a laptop and 1.3 to 4 s on Cloudflare. Loading 100,000
long passages would take about a day with four runs in parallel. Short texts are much faster.

### Searching

1. Read the manifest. Turn the query into a vector while the footers are fetched.
2. Find the documents that `filter` and `-excluded` allow, and read their order by `id`, for equal scores.
3. Read the `vectors` files in pieces of 4 MB, compare, keep the best 100 and release the piece. Memory stays the same
   however large the index is. If a filter leaves few documents, only their part of the file is read.
4. For `both`, combine the list with that of the search by words, which ran while the query became a vector.
5. Fetch stored fields for the final hits.

**Comparing with all vectors is exact, and good enough up to about 100,000 passages** (to measure). Comparing
takes 3 ms on a laptop; reading the 39 MB is what counts, probably 1 to 2 s on Cloudflare and less for smaller
indexes. The limit of 64 MB per search (section 6) ends it at about 160,000, with a clear error.

**Beyond that: groups.** While merging, similar vectors are stored next to each other, and the file starts with the
centre of each group. A search reads the centres, then only the nearest groups: two rounds and perhaps a
tenth of the bytes, but it can miss a hit. Graph indexes such as HNSW need many small reads that depend on each
other, which is slow on object storage. Files already list document numbers, so groups don't need a new layout.

### Not planned yet

- Vectors made by the calling app, or several vectors per document
- Finding documents similar to a given one
- Searching images or sound

## 13. Testing

- **Compare with plain Tantivy.** Random documents, updates and queries must give the same hits as one
  ordinary in-memory Tantivy index.
- **Crash everywhere.** Stop the indexer after every step and restart: no document lost or doubled.
- **Races.** Two indexers and a merge at once, always ending in a valid manifest.
- **Deletion.** Stopped after every step, with and without a new index of the same name, and at random while everything else
  runs. No document of an old index may appear in a new one, and no file or row of it may stay.
- **Same results everywhere.** One set of documents and queries runs on every target,
  allowing for the last digit of scores.
- **Search by meaning.** Most tests use a fake model that makes vectors from words, and a few the real one. The nearest
  documents must equal those of a plain comparison with all vectors. The crash, race and same-results tests
  also cover embedding, merges during it, and a model that fails.
- **Measurements.** Requests, bytes, time and memory per search, for 1, 8, 32 and 64 segments.

## 14. Plan

| Step | Result | Done when |
|---|---|---|
| **0. Experiment** | Tantivy segments built, merged and searched by partial reads from a bucket | Works locally **and** in a plain Cloudflare Worker within 128 MB |
| 1. Core | Add documents, index, search, locally | Comparison and crash tests pass |
| 2. Updates | Replace, delete, merge, clean up | Race tests pass |
| 3. Service | Version numbers for documents, limits | Another app can use it with `.send_later()`, in any order |
| 4. Clouds | A deploy crate that is always private. AWS first, then Cloudflare, Azure and Google Cloud | Same results on each, costs measured |
| 5. Meaning | Search by meaning (section 12) | Same nearest documents as an exact comparison, crash and race tests pass, memory measured on Cloudflare |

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
Still to do: refusing changes when too many wait, and a limit and warning for large indexes (section 17).

**Step 4:** Gheppio ran on AWS (2026-12-29), with made-up documents of about 2 KB, a tenth of them replacements:

| Index | Search | One indexing run |
|---|---|---|
| 15 MB, 7,000 documents | 55 to 180 ms | 1 to 2 s |
| 100 MB, 63,000 documents | 250 to 640 ms | about 2 s |
| 400 MB, 260,000 documents | refused | about 9 s, at most 18 s |

No batch was set aside, and memory stayed at 112 MB or less. It showed two problems, both fixed since then:

- **The footers were 17% of the index**, because they held complete word dictionaries. At about 375 MB they alone
  exceeded the 64 MB a search may read. Now dictionaries are read in blocks: a search reads about 0.3 to 0.6 MB
  of a 10 MB segment instead of 2 MB or more, for one more round.
- **14,000 `deletes` files for 290 batches**, one per batch and segment, were most of the cost. Now a batch writes one.

Measured again with both fixed (2026-12-30, version 0.0.2), with a faster load:

| Index | Search |
|---|---|
| 15 MB, 11,000 documents | 70 to 250 ms |
| 100 MB, 83,000 documents | 140 to 440 ms |
| 393 MB, 316,000 documents | 400 to 1,330 ms |

The footers are now 0.1% of the index, and memory stayed at 119 MB or less. A phrase is the slowest search. The new
problem was indexing: a batch of 1,000 documents takes 2 to 3 s in the full index when nothing else runs, but under the
steady load runs took 20 to 30 s and once 73 s, because about seven handlers did the same work. They also used up the
10 functions that the account may run at once, so AWS refused requests.

Now one handler indexes at a time (section 5). The same load up to 401 MB, on the same day:

| | Several at once | One at a time |
|---|---|---|
| Computing for indexing | 4,764 s | 524 s |
| Requests that AWS refused | 319, then the test gave up at 354 MB | none |
| Files stored at the end | 2,520 | 183 |

Searches took 0.4 to 1.6 s at 401 MB. What limits indexing now is looking up every `id` in every segment (section 5):
above 300 MB, about 8 batches of 1,000 documents took 15 s. The load was faster than that, so a batch waited up to
about 2.5 minutes to become searchable. Since 2026-12-31 a run finds all its `id`s in one pass per segment (section 17).

**Step 5:** Tantivy and the model fit together in Cloudflare's local runtime, and search by meaning works locally
(2026-12-29, section 12). Its results equal an exact comparison, with a fake model and with the real one, and crashes
and races lose no vector.

On AWS (2026-12-30), 54 pages of about 230 words and 6 short texts were ready after 115 s, including the first download of the model.
Embedding took about 4 s per document with 512 MB of memory, of which it used 89 MB. A search by meaning took about
0.2 s. Searches by words were as fast as without embedding, since AWS runs them in other copies of the function. In this
small test `both` often ranked unrelated pages first, because they contain common words of the question such as "when" and "the".
That needs a fair test with real questions.

**Cloudflare (2026-12-30),** on the paid plan. The Worker is 1.75 MB compressed.

| Index | Search | Where AWS took |
|---|---|---|
| 16 MB, 13,000 documents | 0.3 to 0.8 s, once 1.8 s | 0.1 to 0.25 s |
| 100 MB, 79,000 documents | 0.8 to 7 s | 0.1 to 0.5 s |

- **Memory is enough so far.** For more than three minutes, documents were added to an index of 100 to 147 MB while the
  model made vectors and four searches ran at a time. All 834 searches got an answer, and no run was stopped. How close
  that is to 128 MB is unknown, because Cloudflare doesn't report it.
- **Computing time was too little at first.** All four shares ran in one run, which was stopped after 32 s and started again: 8 of 60
  documents were done after about 15 minutes. With one share at a time, a run takes up to 15 s, and 60 documents take about 4 minutes.
- A search by meaning in 60 documents took 0.5 to 0.9 s, with the same scores as on AWS.
- **Indexing** 80,000 documents of 2 KB took 4.5 minutes. It fell behind the load, as on AWS, by up to 51 batches.

**Step 0 decides the design.** If Tantivy can't run in a Worker, the choices are:

1. index and search with a simpler format of our own, which is more work and has fewer features;
2. leave Cloudflare out at first, giving up one of Rondine's promises.

## 15. Risks

| Risk | Response |
|---|---|
| Tantivy doesn't officially support WebAssembly (#541 is still open), so an upgrade could break it | It works unpatched in step 0. Pin the version and run the Worker tests on every upgrade |
| Too slow because of many storage requests | One file per segment, cached footers, fewer segments |
| Still too slow on Cloudflare, where memory is small | Rondine could offer a cache that survives between requests, in a Durable Object there. Doesn't help with the 128 MB limit or WebAssembly |
| Cold searches of large indexes are too slow on Cloudflare: 6 connections and 128 MB per Worker | `get_ranges` in Rondine, and a smaller size target there until then. Splitting a search over several Workers doesn't help, because they share the 6 connections of the first request, but Durable Objects do (section 17) |
| A plain Worker on Cloudflare's free plan can't index | Ask for the paid plan. Indexing in a Durable Object may work on the free one (not tried) |
| Many tiny segments from frequent small writes | Index waiting batches together; merge early |
| Memory for Tantivy and the model together is tight in a Worker: up to 119 of 128 MB with 2 merges and 2 searches at once, without JavaScript's copies | The rules in section 12; measure on Cloudflare before a release. If it fails, a small private app of its own makes the vectors |
| A search waits while the same Worker embeds a passage, 1 to 4 s | Pause between passages; measure. The separate app would solve this too |
| Tantivy changes its file format | Pin the version; store it in the manifest; test upgrades |
| Storage request charges exceed the savings on busy indexes | Measure; publish the point where a server is cheaper |

## 16. Open questions

1. Is Gheppio only a service, or also a library that a Rondine app can include and call directly?
   Calls between apps make the service easy to use from other apps, so a library
   is less needed.
2. What is the first real use: Stormo's memory, documentation search, or something else?
3. Which languages matter first?
4. Is a day for 100,000 long passages fast enough? More runs in parallel are faster, but use up more of an account's
   limit on functions that run at once.

## 17. Large indexes

Status: steps 1 and 2 work on AWS and Cloudflare since 2026-12-31 (Rondine 0.0.12), tried with 1 GB. Adding documents was too slow at
that size, which step 3 fixed on both. Numbers marked "to measure" are starting guesses.

The goal: an app keeps adding documents to one index, and Gheppio decides how to spread the work. Nobody chooses a number of
shards, and an index that fits in one function works exactly as today.

### The idea: split the work, not the documents

An index already consists of small files that never change, the segments. So a large index doesn't have to become several
small ones. Its segments are divided into **groups**, and each group is searched by a function run of its own, a **helper**.

| | Groups of segments (chosen) | Small indexes, documents assigned by `id` |
|---|---|---|
| Growing | A new group starts with the next segments. No data is copied | An index that is full must be divided while it changes |
| One consistent version | Yes, there is still one manifest | Needs an agreement between several manifests |
| Search | Every group | Every small index, so the same |
| Finding older versions of a document | In all groups | In one small index |
| Adding documents | One indexer per index | One per small index |

The second way is only better at adding documents. It becomes necessary when one indexer or one manifest isn't enough (see
"Where it ends"), and it can be added then without changing how groups work.

### Groups

- Each segment's entry in the manifest gets a `group` number. Every manifest replacement puts new segments into the smallest group,
  adds a group when the average exceeds the target size, and gives one up when the others would be less than three quarters full
  with its segments. Otherwise at most 4 segments change groups at a time, so that what helpers have in memory stays useful.
- **The target size** is a setting of the deployment, `GHEPPIO_GROUP_MB`, because clouds differ. The app declares
  a default for each (`var_on`), and a deployment can set another value. The code that runs still doesn't know which cloud it is on. A group is also full at 50,000 vectors (20 MB).

| | Group | 32 groups | Why |
|---|---|---|---|
| Default, AWS | 300 MB | 9.6 GB | 400 MB took 0.4 to 1.6 s in one run. Fewer groups cost less and use fewer of the functions an account may run at once |
| Cloudflare | 32 MB | 1 GB | 16 MB took 0.3 to 0.8 s, 100 MB up to 7 s |

- With one group, the request searches it itself, as today, without a helper.
- `group` is optional in the manifest, so existing indexes don't have to be created again.

### Searching

1. The request reads the manifest once. For `meaning` and `both` it also turns the query into a vector, once.
2. **Count.** Each helper gets the entries of its group's segments and the query. It opens them and returns how many documents and
   words there are, how often each word of the query occurs, and what each `prefix*` stands for.
3. The request adds these up.
4. **Rank.** The helpers get the totals and return their best hits, which the request merges by score and `id`.

- **Results are exactly those of a search in one run,** not an approximation. Today's code already adds up the counts of all
  segments first and then ranks each segment on its own. Other search engines often skip the count, and then scores depend on
  where documents happen to be stored.
- **All helpers search the same version,** because they get the entries from the request and don't read the manifest.
- **By meaning** needs no count, since similarities don't depend on other documents. (Only a `prefix*` is counted, because its limit
  of 1,000 words applies to the whole index.) Each helper returns as many hits as asked for. For `both`, it returns its best 100 by words and by
  meaning, and the two lists are combined only after merging, because ranks in one group say nothing.
- **Stored fields** come with the hits, up to 256 KB per helper. The request asks again for those of a final hit that didn't fit.
- **A helper that fails,** or takes longer than 12 seconds, is asked once more. If it fails again, the search answers `503`. It never returns results of only
  some groups.
- **The byte budget** of 64 MB applies per helper instead of per search, and so does memory.
- **What it costs in time:** two more trips between functions. The second may reach another copy, which has to read the blocks again.

**Helpers remember.** Footers and the blocks used last stay in memory between requests, up to 32 MB per process (to measure). They can't
be outdated, because files never change. A helper finds them only by chance, because Rondine decides where it runs. If measurements show
that it's worth it, Rondine could later get a hint to send the same group to the same memory.

### Adding documents

**Finding older versions** slowed indexing down in large indexes, because each run looked up every incoming `id` on its own in every
segment. Nearly all of that was computing time, about 10 µs per `id` and segment, not waiting for the bucket. Now a run finds them in one
pass per segment. Measured on a laptop (2026-12-31), runs of 10,000 documents of 30 words, segments never merged:

| Time of a run | One by one | One pass |
|---|---|---|
| Growing `id`s, 22 segments | 0.10 s | 0.05 s |
| Random `id`s, 22 segments | 0.65 s | 0.07 s |
| Replacing documents all over the index, 23 segments | 4.5 s (random `id`s 1.2 s) | 0.07 s (0.09 s) |

An empty index takes 0.05 s.

**On both clouds up to 1 GB** (2026-12-31, about 880,000 documents, random `id`s), every batch arrived, none was set aside, and the 12 batches
looked up at 550 MB and at 1 GB were complete:

| | Before | One pass |
|---|---|---|
| AWS, slowest indexing run | 30 s | 7 s |
| Cloudflare, most computing time of a run, of 30 s allowed | exceeded 11 times | 14 s, never exceeded in the runs seen |
| 10,000 documents replaced all over the full index, until searchable | not measured | 38 s on AWS, 93 s on Cloudflare, of which sending took about 34 s |

The log on Cloudflare has a gap of 26 minutes, at roughly 480 to 700 MB. A run there works on up to five groups of batches.

What still grows on Cloudflare is waiting for the bucket: the longest run took 40 s in the small index and 134 s at 1 GB. Up to 21 batches waited
at times. The dictionaries take at least two requests per segment and group of batches, and a Worker has 6 connections. Beyond 1 GB, helpers
should therefore do this step on Cloudflare, one per group. They need no change to the files. A filter per segment would save fewer requests.

Everything else stays: one indexer per index, conditional manifest replacement, the same clean-up and deletion. Merges may combine
segments of different groups, and the result goes to the smallest one.

### What Rondine needs

A **fan-out**, available since Rondine 0.0.12: a portable way for an app to run one of its own handlers for many inputs at the same time and wait for all answers:

```rust
let answers: Vec<Result<GroupHits>> = ctx.fan_out(search_group, inputs).concurrency(32).await;
```

- **Each piece gets its own computing time, and as far as possible its own memory and connections.** Rondine decides where it runs: on
  AWS the Lambda function invokes itself, on Cloudflare Durable Objects with names from a fixed set do the work and store nothing, on Azure and
  Google Cloud it is a private call to itself, and locally a task.
- **`concurrency`** is how many pieces of one fan-out run at once. The others wait. Gheppio takes it from a setting of the deployment,
  `GHEPPIO_FAN_OUT`, which is 32 by default and at most. There can be more groups than that: the others take turns.
- **When the cloud refuses a piece** because too many functions run, Rondine waits briefly and tries it again until the time is up. That is
  safe, because a refused piece never started. A piece that started and failed isn't repeated by Rondine.

**Measured on Cloudflare (2026-12-30)** with a small Worker. Each part read 12 pieces of 256 KB from the bucket; median of 4 rounds:

| Parts | One Worker | A Worker that calls itself | One Durable Object per part |
|---|---|---|---|
| 1 | 0.27 s | 0.24 s | 0.34 s |
| 4 | 0.69 s | 0.66 s | 0.52 s |
| 16 | 3.1 s | 2.9 s | 0.54 s |

A Worker that calls itself stays in the same memory and shares the 6 connections. Durable Objects had almost always memory of their
own and didn't share the connections. Not measured: more than 16, several searches in the same object at once, and real searches.

### Measured with 1 GB (2026-12-31)

About 880,000 documents of 300 words, in 4 groups on AWS (512 MB of memory) and about 32 on Cloudflare. Words only. Times on AWS are those of
the function, on Cloudflare they include the way from a computer in Europe. Of 12 batches looked up at each size, all were complete.

| Median of a search, one at a time | AWS | Cloudflare |
|---|---|---|
| 100 MB | 0.3 s | 1.7 s |
| 400 MB | 0.8 s | 2 to 5 s |
| 1 GB | 1.1 s | 3 s, single ones up to 12 s |

- **A piece** took 0.3 to 0.4 s on AWS (the slowest 1.1 s) with 100 MB of memory. On Cloudflare it took 0.3 to 1 s, but only 25 ms of computing
  time: it waits for the bucket. So larger groups may do there, too (to measure).
- **An AWS account with 10 functions** can't search a large index ten times at once: the searches take all functions, none is left
  for their pieces, and most end with `503` after about 22 s. Gheppio doesn't work around that, because accounts normally allow 1,000.
- **Ten at once on Cloudflare** took 5 s in the median and up to 18 s. None failed.
- **Adding documents** got slower with the index, because each run looked up every `id` in every segment (before step 3). On AWS single runs took up
  to 30 s. On Cloudflare they exceeded the 30 s of computing time from about 550 MB on, 11 times until 1 GB. The next try did the work, and no batch
  was set aside, but that isn't certain to go well in larger indexes.

**First runs on Azure and Google Cloud (2027-01-02),** with 2,048 MB and at most 16 requests per instance, because requests share the
memory there. A small index gave the same results as on AWS and Cloudflare: words, filter, meaning, `both`, replacing, deleting. On Azure
(Sweden Central), one search at a time took 0.21 s in an index of 102 MB (95%: 0.28 s), and ten at a time 0.97 s (95%: 1.5 s), from a
computer in Europe. All 12 batches looked up were complete.

| One search at a time, over the internet | 95% | Ten at a time | 95% |
|---|---|---|---|
| Azure, 189 MB: 0.25 s | 0.33 s | 1.5 s | 2.3 s |
| Google Cloud, 103 MB: 0.33 s | 0.42 s | 0.59 s | 1.5 s |
| Google Cloud, 404 MB: 1.4 s | 1.8 s | 2.3 s | 6.2 s |

- **Google Cloud** took 300 MB of documents in about 90 s. No request failed, and 12 batches looked up at each size were complete. Memory isn't the limit: 99% of the time an
  instance used at most 7% of its 2,048 MB. Probably computing time is, because pieces share the processor of an instance. Fewer requests per instance may help (to measure).
- **On Azure every search over several groups fails** with `503` in Rondine 0.0.18. Azure sends the pieces to the function for all paths, which asks for a key
  in a private app, and answers `401`. Reported to Rondine. Indexing isn't affected.

### What a search costs

It grows with the index, because every segment is asked. If a segment takes about 10 storage requests (to measure) and has
16 MB, then without anything in memory:

| Index | Storage requests per search | 1,000 searches, storage requests only |
|---|---|---|
| 100 MB | 60 | about $0.03 |
| 1 GB | 640 | about $0.25 |
| 9.6 GB | 6,000 | about $2.40 |

These use list prices of about $0.40 per million reads and leave out computing time. Splitting makes large searches fast, not cheap. What
helpers remember makes them cheaper, and so would larger segments, once merging doesn't need them in memory.

**Functions at once.** AWS normally allows 1,000 per account and region, but new accounts often have less, such as 10. That covers everything:
searches, indexing, merging and making vectors. AWS refuses more instead of letting them wait. With a low limit, Gheppio still works,
because refused pieces are tried again, but searches in large indexes are slower. If the time runs out, the answer is `503`. Such
an account should ask AWS for a higher limit or lower `GHEPPIO_FAN_OUT`. The README must say so.

### Where it ends

"Any amount" is not true, but the end is much further away:

| What | Roughly at |
|---|---|
| 32 groups (to measure) | 9.6 GB on AWS, 1 GB on Cloudflare |
| The manifest, 400 KB for all segments | 1,300 segments at 300 bytes, so 10 to 20 GB |
| One indexer | About 1 MB of documents per second, or 3 hours for 10 GB |

- **The size limit is this end.** At 32 full groups, new documents are refused with `413`. Deletes are still accepted. From 80% on,
  `GET /indexes/{index}` and the `202` answer have a `warning`. What waits counts, too, with the size it was sent in.
- **Beyond it, documents are assigned by `id`,** each share with a manifest and an indexer of its own. When a share is divided, both new ones can
  start with the same files and hide the documents that aren't theirs, until merges have rewritten them. So nothing has to wait for
  copying. Clean-up must then know that two manifests can list a file. Not planned until someone needs it.

### Tests

- **Same as one run.** Random documents, changes and queries, with 1 to 8 groups and segments assigned at random: same hits, same order and
  the same scores to the last digit, for `words`, `meaning` and `both`.
- **Helpers that fail or are refused,** once and always, in each round. Never an answer with a group missing.
- **Changes during a search:** indexing, merging, moving segments between groups, and deleting the index between the two rounds.
- **Groups stay balanced** while an index grows and shrinks, and few segments move.
- **On AWS and Cloudflare:** an index of 1 GB, cold and warm, one and ten searches at a time, while documents are added. Requests,
  time and cost per search.

### Steps

| Step | Result | Status |
|---|---|---|
| 1 | Count and rank are separate, and groups are in the manifest | Done |
| 2 | Helpers search the groups at the same time | Done |
| 3 | Older versions are found in one pass per segment | Done |
| 4 | Helpers remember footers and blocks | |
| 5 | 1 GB on AWS and Cloudflare. Then set the sizes, the limit and the warning | Measured with 1 GB, before and after step 3. The limit and the warning are next |

**Decide after step 5** whether anyone needs more than this.
