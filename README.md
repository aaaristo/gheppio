# Gheppio

Full-text search that runs in your own AWS, Azure, Google Cloud or Cloudflare account, or on your
laptop, and costs nothing in compute while idle. Built on
[Rondine](https://github.com/aaaristo/rondine). *Gheppio* is Italian for kestrel, the bird that
hovers in place while it searches the ground below. Say "GEP-pyo", with a hard G.

**Status: early.** You can create an index, add documents and search them, locally. Don't deploy it
where others can reach it: there are no API keys yet. Also missing: replacing and deleting documents
(sending an `id` again in a later request can show it twice), merging, and any test on a real cloud.

```http
PUT  /indexes/notes            { "fields": { "title": { "type": "text", "boost": 2, "stored": true },
                                             "owner": { "type": "keyword" } } }
POST /indexes/notes/documents  { "put": [{ "id": "n1", "title": "Kestrels", "owner": "ada" }] }
POST /indexes/notes/search     { "query": "kestrel*", "filter": { "owner": "ada" } }
```

Run the tests with `cargo test`. [`DESIGN.md`](DESIGN.md) explains how it works and what comes next.
