# Gheppio

Full-text search that runs in your own AWS, Azure, Google Cloud or Cloudflare account, or on your
laptop, and costs nothing in compute while idle. Built on
[Rondine](https://github.com/aaaristo/rondine). *Gheppio* is Italian for kestrel, the bird that
hovers in place while it searches the ground below. Say "GEP-pyo", with a hard G.

**Status: early.** It works locally: create an index, add, replace and delete documents, and search
them. It hasn't been tested on a real cloud yet.

**Private by design.** Gheppio serves your other Rondine apps, not browsers. It doesn't check who is
calling, so always deploy it with `Env::new().private()`: then the cloud only lets in your apps.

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

Run the tests with `cargo test`. [`DESIGN.md`](DESIGN.md) explains how it works and what comes next.

## License

Licensed under either the [Apache License 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at
your option. Unless you state otherwise, any contribution you submit is licensed the same way, without
additional terms.
