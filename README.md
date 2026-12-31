# Gheppio

Search by words and by meaning that runs in your own AWS, Azure, Google Cloud or Cloudflare account, or on your
laptop, and costs next to nothing in compute while idle.

**Built on [Rondine](https://github.com/aaaristo/rondine) and
[Tantivy](https://github.com/quickwit-oss/tantivy).** Rondine runs the same code on every cloud. Tantivy, a
search library in Rust inspired by Apache Lucene, builds and searches the index.

*Gheppio* is Italian for kestrel, the bird that hovers in place while it searches the ground below. Say
"GEP-pyo", with a hard G.

**Status: early.** Create an index, add, replace and delete documents, and search them. It works locally and
was tested on AWS, where searches took 0.1 to 0.4 s in an index of 100 MB, and 0.4 to 1.6 s in one of 400 MB. On
Cloudflare they took 0.3 to 0.8 s in an index of 16 MB, but 0.8 to 7 s in one of 100 MB. Azure and Google Cloud
haven't been tried yet.

**Search by meaning** finds documents without a word in common with the query, in about 100 languages. The model
runs inside Gheppio, so no other service sees your texts. On AWS, such a search took about 0.2 s in a small index.

**Private by design.** Gheppio serves your other Rondine apps, not browsers. It doesn't check who is
calling: the cloud only lets in your apps, because `gheppio-deploy` makes every deployment private.

```http
PUT  /indexes/notes            { "fields": { "title": { "type": "text", "boost": 2, "stored": true },
                                             "owner": { "type": "keyword" } } }
POST /indexes/notes/documents  { "put": [{ "id": "n1", "title": "Kestrels", "owner": "ada" }],
                                 "delete": ["n0"] }
POST /indexes/notes/search     { "query": "kestrel*", "filter": { "owner": "ada" } }
DELETE /indexes/notes
```

Deleting an index is final. Its name can be used again at once, for example with other fields.

Give documents a `version` that grows with each change, such as `{ "id": "n1", "version": 7, .. }`, if
changes may arrive out of order: an older one is then ignored. Deletes can have one too:
`"delete": [{ "id": "n0", "version": 8 }]`.

To search by meaning, too, name the fields when you create the index, then choose per search. `both` combines
the two results by rank:

```http
PUT  /indexes/notes            { "fields": { "title": { "type": "text" } }, "meaning": { "fields": ["title"] } }
POST /indexes/notes/search     { "query": "birds that hover", "match": "both" }
```

New documents are found by words within seconds. Their meaning follows in the background, about 4 seconds of
computing for a page of text on AWS. The model reads the first 350 words or so, so split longer texts into several
documents with the same `parent`.

From another Rondine app, declared with `App::new("notes").calls("gheppio")`:

```rust
let query = json!({ "query": "kestrel*", "filter": { "owner": "ada" } });
let found: serde_json::Value =
    ctx.app("gheppio").post("/indexes/notes/search").json(&query).await?.error_for_status()?.json()?;
```

## Deploying

Tried on AWS and Cloudflare. In a clone of this repository, you need Docker and Rondine's command
(`cargo install rondine-cli --locked`). Your account stays out of the source:

```sh
export GHEPPIO_AWS_ACCOUNT=123456789012 GHEPPIO_AWS_REGION=eu-west-1 GHEPPIO_AWS_PROFILE=my-profile
rondine preview aws   # shows what would be created, changes nothing
rondine up aws        # asks, then creates it
```

For Cloudflare, set `GHEPPIO_CLOUDFLARE_ACCOUNT` and use `cloudflare` instead of `aws`. It needs Cloudflare's
paid plan and no Docker.

A large index is searched in groups, each by a function run of its own at the same time. Two settings, taken from the environment
by `rondine up`, change how:

| Setting | Meaning | Default |
|---|---|---|
| `GHEPPIO_GROUP_MB` | Size of a group | 300, on Cloudflare 32 |
| `GHEPPIO_FAN_OUT` | Groups that one search works on at the same time, 1 to 32 | 32 |

A new AWS account may only run 10 functions at once, which covers everything in it. Searches in large indexes still work, but
take longer, and several at once can end with `503`. Ask AWS for more "Concurrent executions" of Lambda under Service Quotas, or lower `GHEPPIO_FAN_OUT`.

An app that calls Gheppio runs in the same account and region, and says where to find it in its own
deploy crate: `Env::new().callee("gheppio", callee("aws", "aws"))`.

To deploy it from your own project instead, add a small app crate next to your deploy crate, because
Rondine deploys apps of the project it runs in. It depends on `gheppio` and `rondine`, and its `lib.rs` is one line:

```rust
pub use gheppio::app;
```

Pass its `app()` to `rondine_deploy::run`, and use `Env::new().private()` for every cloud. On Cloudflare, also set
`.var("GHEPPIO_GROUP_MB", "32")` on the target.

## Development

Run the tests with `cargo test`. [`DESIGN.md`](https://github.com/aaaristo/gheppio/blob/main/DESIGN.md) explains how it works and what comes next.

## License

Licensed under either the [Apache License 2.0](https://github.com/aaaristo/gheppio/blob/main/LICENSE-APACHE) or the [MIT license](https://github.com/aaaristo/gheppio/blob/main/LICENSE-MIT), at
your option. Unless you state otherwise, any contribution you submit is licensed the same way, without
additional terms.
