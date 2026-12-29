# Gheppio

Full-text search that runs in your own AWS, Azure, Google Cloud or Cloudflare account, or on your
laptop, and costs next to nothing in compute while idle.

**Built on [Rondine](https://github.com/aaaristo/rondine) and
[Tantivy](https://github.com/quickwit-oss/tantivy).** Rondine runs the same code on every cloud. Tantivy, a
search library in Rust inspired by Apache Lucene, builds and searches the index.

*Gheppio* is Italian for kestrel, the bird that hovers in place while it searches the ground below. Say
"GEP-pyo", with a hard G.

**Status: early.** Create an index, add, replace and delete documents, and search them. It works locally and
was tested on AWS, where searches took 55 to 640 ms in indexes of up to 100 MB. Above about 375 MB they are
refused for now. The other clouds haven't been tried yet.

**Private by design.** Gheppio serves your other Rondine apps, not browsers. It doesn't check who is
calling: the cloud only lets in your apps, because `gheppio-deploy` makes every deployment private.

```http
PUT  /indexes/notes            { "fields": { "title": { "type": "text", "boost": 2, "stored": true },
                                             "owner": { "type": "keyword" } } }
POST /indexes/notes/documents  { "put": [{ "id": "n1", "title": "Kestrels", "owner": "ada" }],
                                 "delete": ["n0"] }
POST /indexes/notes/search     { "query": "kestrel*", "filter": { "owner": "ada" } }
```

Give documents a `version` that grows with each change, such as `{ "id": "n1", "version": 7, .. }`, if
changes may arrive out of order: an older one is then ignored. Deletes can have one too:
`"delete": [{ "id": "n0", "version": 8 }]`.

From another Rondine app, declared with `App::new("notes").calls("gheppio")`:

```rust
let query = json!({ "query": "kestrel*", "filter": { "owner": "ada" } });
let found: serde_json::Value =
    ctx.app("gheppio").post("/indexes/notes/search").json(&query).await?.error_for_status()?.json()?;
```

## Deploying

Tried on AWS only. In a clone of this repository, you need Docker and Rondine's command
(`cargo install rondine-cli --locked`). Your account stays out of the source:

```sh
export GHEPPIO_AWS_ACCOUNT=123456789012 GHEPPIO_AWS_REGION=eu-west-1 GHEPPIO_AWS_PROFILE=my-profile
rondine preview aws   # shows what would be created, changes nothing
rondine up aws        # asks, then creates it
```

An app that calls Gheppio runs in the same account and region, and says where to find it in its own
deploy crate: `Env::new().callee("gheppio", callee("aws", "aws"))`.

To deploy it from your own project instead, add a small app crate next to your deploy crate, because
Rondine deploys apps of the project it runs in. It depends on `gheppio` and `rondine`, and its `lib.rs` is one line:

```rust
pub use gheppio::app;
```

Pass its `app()` to `rondine_deploy::run`, and use `Env::new().private()` for every cloud.

## Development

Run the tests with `cargo test`. [`DESIGN.md`](https://github.com/aaaristo/gheppio/blob/main/DESIGN.md) explains how it works and what comes next.

## License

Licensed under either the [Apache License 2.0](https://github.com/aaaristo/gheppio/blob/main/LICENSE-APACHE) or the [MIT license](https://github.com/aaaristo/gheppio/blob/main/LICENSE-MIT), at
your option. Unless you state otherwise, any contribution you submit is licensed the same way, without
additional terms.
