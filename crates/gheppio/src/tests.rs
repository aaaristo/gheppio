//! The tests of step 1 (DESIGN.md, section 13), against Rondine's local runtime.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use rondine::prelude::*;
use rondine_local::LocalRuntime;
use serde_json::{json, Value};

use crate::api::{Accepted, IndexInfo, SearchResponse};
use crate::engine::Hit;
use crate::model::*;

enum Crash {
    /// Once, after this many steps.
    After(usize),
    /// Every time at this step.
    At(&'static str),
}

thread_local! {
    static CRASH: RefCell<Option<Crash>> = const { RefCell::new(None) };
    static CRASHED: RefCell<Vec<&'static str>> = const { RefCell::new(vec![]) };
}

thread_local! {
    /// For `interrupt`: whether the work has reached its step, and whether it may go on.
    static REACHED: Cell<bool> = const { Cell::new(false) };
    static GO_ON: Cell<bool> = const { Cell::new(false) };
    /// When set, handlers take turns at random steps.
    static TURNS: RefCell<Option<Random>> = const { RefCell::new(None) };
}
tokio::task_local! {
    /// The step at which this task waits once, until `GO_ON` is set.
    static WAIT_AT: &'static str;
}

pub async fn at_step(name: &'static str) -> Result<()> {
    if WAIT_AT.try_with(|at| *at == name).unwrap_or(false) {
        REACHED.set(true);
        while !GO_ON.get() {
            tokio::task::yield_now().await;
        }
    }
    for _ in 0..TURNS.with_borrow_mut(|t| t.as_mut().map_or(0, |r| r.below(12))) {
        tokio::task::yield_now().await;
    }
    let crash = CRASH.with_borrow_mut(|c| match c {
        Some(Crash::After(0)) => {
            *c = None;
            true
        }
        Some(Crash::After(n)) => {
            *n -= 1;
            false
        }
        Some(Crash::At(at)) => *at == name,
        None => false,
    });
    if crash {
        CRASHED.with_borrow_mut(|l| l.push(name));
        return Err(Error::internal(format!("test crash at `{name}`")));
    }
    Ok(())
}

/// Runs `work` up to a step, then `other` to its end, then the rest of `work`.
async fn interrupt<T>(work: impl Future<Output = T>, at: &'static str, other: impl Future<Output = ()>) -> T {
    let other = async {
        while !REACHED.get() {
            tokio::task::yield_now().await;
        }
        other.await;
        GO_ON.set(true);
    };
    REACHED.set(false);
    GO_ON.set(false);
    futures::join!(WAIT_AT.scope(at, work), other).0
}

fn runtime() -> LocalRuntime {
    LocalRuntime::builder(crate::app()).manual_clock(Timestamp::from_millis(1_800_000_000_000)).build().unwrap()
}

async fn call(rt: &LocalRuntime, req: RawRequest, status: u16) -> RawResponse {
    let res = rt.call(req).await;
    assert_eq!(res.status.as_u16(), status, "{}", res.body_text());
    res
}

async fn create(rt: &LocalRuntime) {
    let fields = json!({ "fields": {
        "title": { "type": "text", "boost": 2, "stored": true },
        "body": { "type": "text" },
        "notes": { "type": "text", "language": "english" },
        "owner": { "type": "keyword", "stored": true },
        "created": { "type": "date", "stored": true },
    } });
    call(rt, RawRequest::put("/indexes/notes").json(&fields), 200).await;
}

async fn add(rt: &LocalRuntime, docs: &[Value]) -> u64 {
    let res = call(rt, RawRequest::post("/indexes/notes/documents").json(&json!({ "put": docs })), 202).await;
    res.body_json::<Accepted>().unwrap().sequence
}

async fn change(rt: &LocalRuntime, put: &[Value], delete: &[&str]) -> u64 {
    send(rt, json!({ "put": put, "delete": delete })).await
}

async fn send(rt: &LocalRuntime, req: Value) -> u64 {
    call(rt, RawRequest::post("/indexes/notes/documents").json(&req), 202).await.body_json::<Accepted>().unwrap().sequence
}

async fn current(rt: &LocalRuntime) -> Manifest {
    manifest(rt.ctx(), "notes").await.unwrap().1
}

async fn stored(rt: &LocalRuntime) -> BTreeSet<String> {
    let list = rt.ctx().bucket::<Files>().list("notes/", None).await.unwrap();
    assert!(list.cursor.is_none());
    list.items.into_iter().map(|b| b.key).collect()
}

/// Exactly the files that the manifest lists.
fn listed(m: &Manifest) -> BTreeSet<String> {
    let deletes = m.segments.iter().filter_map(|s| s.deletes.as_ref()).map(|d| deletes_path("notes", d.file));
    m.segments.iter().map(|s| segment_path("notes", s.id)).chain(deletes).chain(m.removed.map(|id| removed_path("notes", id))).collect()
}

/// Runs the hourly clean-up when everything unused is old enough.
async fn clean_up(rt: &LocalRuntime) {
    rt.advance(2.hours());
    rt.tick("clean_all").await.unwrap();
    settle(rt).await;
}

async fn index(rt: &LocalRuntime) {
    crate::indexing::run(rt.ctx(), IndexBatches { index: "notes".into() }).await.unwrap();
}

async fn find(rt: &LocalRuntime, req: Value) -> Vec<Hit> {
    call(rt, RawRequest::post("/indexes/notes/search").json(&req), 200).await.body_json::<SearchResponse>().unwrap().hits
}

async fn ids(rt: &LocalRuntime, query: &str) -> Vec<String> {
    find(rt, json!({ "query": query, "limit": 100 })).await.into_iter().map(|h| h.id).collect()
}

async fn info(rt: &LocalRuntime) -> IndexInfo {
    call(rt, RawRequest::get("/indexes/notes"), 200).await.body_json().unwrap()
}

/// Delivers everything, including messages that wait for a retry.
async fn settle(rt: &LocalRuntime) {
    for _ in 0..20 {
        rt.drain().await.unwrap();
        rt.advance(61.seconds());
    }
}

#[tokio::test]
async fn the_example_in_the_design() {
    let rt = runtime();
    create(&rt).await;
    let n = add(&rt, &[
        json!({ "id": "n1", "title": "Kestrels", "body": "They hover while hunting", "owner": "ada", "created": "2026-12-28T10:00:00+01:00" }),
        json!({ "id": "n2", "title": "Swallows", "body": "They hunt while flying", "owner": "bob", "parent": "birds", "notes": "Hunting insects" }),
    ]).await;
    rt.drain().await.unwrap();

    let hits = find(&rt, json!({ "query": "hover hunting", "filter": { "owner": "ada" }, "limit": 10, "at_least": n })).await;
    assert_eq!(hits.len(), 1);
    assert_eq!(serde_json::to_value(&hits[0].fields).unwrap(), json!({ "title": "Kestrels", "owner": "ada", "created": "2026-12-28T09:00:00Z" }));

    for (query, expected) in [
        ("they", vec!["n1", "n2"]),
        ("\"while hunting\"", vec!["n1"]),
        ("\"hunting while\"", vec![]),
        ("they -hover", vec!["n2"]),
        ("-hover", vec!["n2"]),
        ("", vec!["n1", "n2"]),
        ("!", vec![]),
        ("kest*", vec!["n1"]),
        ("title:they", vec![]),
        ("title:KESTRELS", vec!["n1"]),
        ("notes:hunted", vec!["n2"]), // the only field with a language
        ("body:hunted", vec![]),
        ("owner:bob", vec!["n2"]),
        ("owner:b*", vec!["n2"]),
        ("parent:birds", vec!["n2"]),
        ("id:n1", vec!["n1"]),
        ("created:2026-12-28T09:00:00Z", vec!["n1"]),
    ] {
        let mut found = ids(&rt, query).await;
        found.sort();
        assert_eq!(found, expected, "{query}");
    }
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let rt = runtime();
    create(&rt).await;
    create(&rt).await; // repeating is harmless
    let other = json!({ "fields": { "title": { "type": "keyword" } } });
    call(&rt, RawRequest::put("/indexes/notes").json(&other), 409).await;
    call(&rt, RawRequest::put("/indexes/No").json(&other), 400).await;
    for fields in [json!({}), json!({ "id": { "type": "text" } }), json!({ "version": { "type": "keyword" } }), json!({ "a b": { "type": "text" } }),
        json!({ "a": { "type": "text", "boost": 0 } }), json!({ "a": { "type": "text", "language": "klingon" } }),
        json!({ "a": { "type": "text", "sortable": true } })] {
        call(&rt, RawRequest::put("/indexes/other").json(&json!({ "fields": fields })), 400).await;
    }
    call(&rt, RawRequest::get("/indexes/other"), 404).await;

    let docs = "/indexes/notes/documents";
    for doc in [json!({ "id": "" }), json!({ "title": "no id" }), json!({ "id": "a", "color": "red" }),
        json!({ "id": "a", "title": 3 }), json!({ "id": "a", "version": "7" }), json!({ "id": "a", "version": -1 }), json!({ "id": "a", "created": "yesterday" }), json!({ "id": "a", "owner": [1] })] {
        call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "fine" }, doc] })), 400).await;
    }
    call(&rt, RawRequest::post(docs).json(&json!({ "put": [] })), 400).await;
    call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "a" }], "delete": ["b", "a"] })), 400).await;
    for delete in [json!([{ "id": "a", "version": 2 }]), json!([{ "id": "b" }]), json!([{ "id": "b", "version": "2" }]), json!([3])] {
        call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "a" }], "delete": delete })), 400).await;
    }
    call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "a" }], "remove": ["b"] })), 400).await;
    call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "a", "body": "x".repeat(1_000_001) }] })), 413).await;
    // the limit counts both lists together
    let many = |deletes: usize| json!({ "put": [{ "id": "a" }], "delete": (0..deletes).map(|n| format!("d{n}")).collect::<Vec<_>>() });
    let res = call(&rt, RawRequest::post(docs).json(&many(1_000)), 413).await;
    assert!(res.body_text().contains("1001 entries"), "{}", res.body_text());
    assert_eq!(info(&rt).await.accepted, 0);
    call(&rt, RawRequest::post(docs).json(&many(999)), 202).await;

    let search = "/indexes/notes/search";
    for (req, status) in [
        (json!({ "query": "a", "limit": 0 }), 400),
        (json!({ "query": "a", "limit": 101 }), 400),
        (json!({ "query": "a", "filter": { "body": "a" } }), 400),
        (json!({ "query": "a", "filter": { "color": "a" } }), 400),
        (json!({ "query": "a b c d e f g h i j k" }), 413),
    ] {
        call(&rt, RawRequest::post(search).json(&req), status).await;
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn words(&mut self, n: usize) -> Vec<String> {
        const WORDS: [&str; 24] = ["kestrel", "kes", "keel", "hover", "hovering", "hunt", "field", "mouse", "wing", "wind", "tail",
            "egg", "nest", "tree", "barn", "falcon", "sky", "red", "brown", "small", "fast", "sharp", "eye", "claw"];
        (0..n).map(|_| { let a = self.below(24); WORDS[a.min(self.below(24))].to_string() }).collect()
    }
}

type Test = Box<dyn Fn(&[String]) -> bool>;

/// Many small segments must answer like one ordinary index, and match what a simple loop finds.
#[tokio::test]
async fn many_segments_search_like_one() {
    let (many, one) = (runtime(), runtime());
    create(&many).await;
    create(&one).await;
    let mut r = Random(7);
    let mut texts: BTreeMap<String, (Vec<String>, Vec<String>, String)> = BTreeMap::new();
    let mut everything = vec![];
    for batch in 0..12 {
        let mut docs = vec![];
        for i in 0..1 + r.below(16) {
            let id = format!("d{:03}", (batch * 100 + i) * 7 % 1201);
            let (tn, bn) = (r.below(4), 1 + r.below(12));
            let (title, body, owner) = (r.words(tn), r.words(bn), format!("o{}", r.below(3)));
            docs.push(json!({ "id": id, "title": title.join(" "), "body": body.join(" "), "owner": owner }));
            texts.insert(id, (title, body, owner));
        }
        add(&many, &docs).await;
        many.drain().await.unwrap(); // a segment per batch, some of them merged later
        everything.extend(docs);
    }
    add(&one, &everything).await;
    one.drain().await.unwrap();
    assert_eq!((info(&many).await.segments, info(&one).await.segments), (3, 1));
    assert_eq!(info(&many).await.documents as usize, texts.len());

    let contains = |words: &[String], phrase: &[String]| words.windows(phrase.len()).any(|w| w == phrase);
    let (mut with_hits, mut full) = (0, 0);
    for _ in 0..400 {
        // the same query as text, and as a function
        let mut query = vec![];
        let mut wanted: Vec<Test> = vec![];
        let mut excluded: Vec<Test> = vec![];
        for _ in 0..1 + r.below(3) {
            let minus = r.below(5) == 0;
            let (text, test): (String, Test) = match r.below(4) {
                0 => {
                    let p = r.words(2);
                    (format!("\"{}\"", p.join(" ")), Box::new(move |w| contains(w, &p)))
                }
                1 => {
                    let w = r.words(1).remove(0);
                    let start = w[..1 + r.below(w.len() - 1)].to_string();
                    (format!("{start}*"), Box::new(move |l| l.iter().any(|w| w.starts_with(&start))))
                }
                _ => {
                    let w = r.words(1).remove(0);
                    (w.clone(), Box::new(move |l| l.contains(&w)))
                }
            };
            query.push(if minus { format!("-{text}") } else { text });
            if minus { excluded.push(test) } else { wanted.push(test) }
        }
        let owner = (r.below(3) == 0).then(|| format!("o{}", r.below(3)));
        let limit = [1, 5, 100][r.below(3)];
        let mut req = json!({ "query": query.join(" "), "limit": limit });
        if let Some(o) = &owner {
            req["filter"] = json!({ "owner": o });
        }

        let (a, b) = (find(&many, req.clone()).await, find(&one, req.clone()).await);
        assert_eq!(a, b, "{req}");

        let either = |f: &dyn Fn(&[String]) -> bool, t: &(Vec<String>, Vec<String>, String)| f(&t.0) || f(&t.1);
        let expected: BTreeSet<_> = (texts.iter())
            .filter(|(_, t)| wanted.is_empty() || wanted.iter().any(|f| either(f, t)))
            .filter(|(_, t)| !excluded.iter().any(|f| either(f, t)))
            .filter(|(_, t)| owner.as_ref().is_none_or(|o| *o == t.2))
            .map(|(id, _)| id.clone())
            .collect();
        let found: BTreeSet<_> = a.iter().map(|h| h.id.clone()).collect();
        assert_eq!(a.len(), found.len(), "a hit twice: {req}");
        assert_eq!(a.len(), expected.len().min(limit), "{req}");
        assert!(found.is_subset(&expected), "{req}");
        assert!(a.windows(2).all(|w| (w[1].score, &w[0].id) < (w[0].score, &w[1].id)), "order: {req}");
        with_hits += !a.is_empty() as u32;
        full += (expected.len() > limit) as u32;
    }
    assert!(with_hits > 250 && full > 50, "the queries test too little: {with_hits}, {full}");
}

/// Stops the work after every step in turn, while documents are added, replaced, deleted, merged and
/// cleaned up. Nothing may be lost, doubled or left behind.
#[tokio::test]
async fn a_crash_after_any_step_loses_nothing() {
    let mut steps = BTreeSet::new();
    for n in 0.. {
        assert!(n < 400, "the steps don't end");
        let rt = runtime();
        create(&rt).await;
        CRASHED.take();
        CRASH.set(Some(Crash::After(n)));
        let mut expected = BTreeSet::new();
        for b in 0..7 {
            let put = [json!({ "id": format!("a{b}"), "body": "kestrel" }), json!({ "id": "same", "body": format!("kestrel v{b}") })];
            let gone = format!("a{}", (b - 2).max(0));
            let delete = if b >= 2 { vec![json!({ "id": gone, "version": 1 })] } else { vec![] };
            let req = json!({ "put": put, "delete": delete });
            let before = CRASHED.with_borrow(|c| c.len());
            let res = rt.call(RawRequest::post("/indexes/notes/documents").json(&req)).await;
            // what was not accepted must have no effect; after this step only the answer is missing
            let answer_lost = CRASHED.with_borrow(|c| c[before..].contains(&"accept: batch noted"));
            if res.status.as_u16() == 202 || answer_lost {
                expected.insert(format!("a{b}"));
                expected.insert(format!("same v{b}"));
                if b > 0 {
                    expected.retain(|e| *e == format!("same v{b}") || !e.starts_with("same"));
                }
                if b >= 2 {
                    expected.remove(&gone);
                }
            }
            if b % 3 != 0 {
                let _ = rt.drain().await;
            }
        }
        settle(&rt).await;
        clean_up(&rt).await;
        clean_up(&rt).await; // after a crash in the first one
        let crashed = CRASHED.take();
        let Some(at) = crashed.first() else {
            assert!(CRASH.take().is_some());
            break;
        };
        steps.insert(*at);

        let mut found = BTreeSet::new();
        for id in ids(&rt, "kestrel").await {
            let name = match id.as_str() {
                "same" => {
                    let mut versions = vec![];
                    for b in 0..7 {
                        if ids(&rt, &format!("v{b}")).await == ["same"] {
                            versions.push(b);
                        }
                    }
                    assert_eq!(versions.len(), 1, "after a crash at step {n}, `{at}`");
                    format!("same v{}", versions[0])
                }
                _ => id,
            };
            assert!(found.insert(name), "doubled after a crash at step {n}, `{at}`");
        }
        assert_eq!(found, expected, "after a crash at step {n}, `{at}`");
        let i = info(&rt).await;
        assert_eq!((i.applied, i.set_aside.len(), rt.dead_letters().unwrap().len()), (i.accepted, 0, 0), "{at}");
        assert_eq!(i.documents as usize, expected.len(), "{at}");
        assert_eq!(stored(&rt).await, listed(&current(&rt).await), "after a crash at step {n}, `{at}`");
        let rows = rt.ctx().table::<Record>().query(Record::partition(&"notes".to_string())).await.unwrap();
        let rows: Vec<_> = rows.items.iter().map(|r| r.item.as_str()).filter(|i| *i != TRIAL).collect();
        assert_eq!(rows, [COUNTER, MANIFEST], "{at}");
    }
    let all = ["accept: batch noted", "accept: file written", "clean up: abandoned file deleted", "clean up: file deleted", "clean up: retired files deleted",
        "index: deletes uploaded", "index: manifest replaced", "index: segment built", "index: segment uploaded", "index: started",
        "index: try noted", "merge: manifest replaced", "merge: segment built", "merge: segment uploaded"];
    assert_eq!(steps, BTreeSet::from(all));
}

#[tokio::test]
async fn a_batch_that_always_fails_is_set_aside() {
    let rt = runtime();
    create(&rt).await;
    let docs = |n: u32| [json!({ "id": format!("n{n}"), "body": "kestrel" })];
    add(&rt, &docs(1)).await;
    add(&rt, &docs(2)).await;
    add(&rt, &docs(3)).await;
    let bucket = rt.ctx().bucket::<Files>();
    let rows = rt.ctx().table::<Record>().query(Record::partition(&"notes".to_string())).sort_key(SortKey::begins_with(BATCH_PREFIX)).await.unwrap();
    let Data::Batch(second) = &rows.items[1].data else { panic!() };
    let path = batch_path("notes", second.file);
    bucket.put(path.clone(), "damaged").await.unwrap();
    settle(&rt).await;

    let i = info(&rt).await;
    assert_eq!((i.accepted, i.applied, i.set_aside), (3, 3, vec![2]));
    assert_eq!(ids(&rt, "kestrel").await, ["n1", "n3"]);
    assert_eq!(bucket.get(path).await.unwrap().bytes, "damaged", "its file is kept");
    assert!(rt.dead_letters().unwrap().is_empty());
    add(&rt, &docs(4)).await;
    rt.drain().await.unwrap();
    assert_eq!(ids(&rt, "kestrel").await, ["n1", "n3", "n4"]);
}

#[tokio::test]
async fn a_lost_message_strands_nothing() {
    let rt = runtime();
    create(&rt).await;
    CRASH.set(Some(Crash::At("index: started")));
    let n = add(&rt, &[json!({ "id": "n1", "body": "kestrel" })]).await;
    settle(&rt).await;
    CRASH.take();
    assert_eq!(rt.dead_letters().unwrap().len(), 1);
    settle(&rt).await;
    assert_eq!(info(&rt).await.applied, 0);

    rt.tick("requeue_waiting").await.unwrap();
    rt.drain().await.unwrap();
    assert_eq!(find(&rt, json!({ "query": "kestrel", "at_least": n })).await.len(), 1);
}

/// Several messages for one index are normal, and must not make a healthy batch look bad.
#[tokio::test]
async fn many_handlers_do_not_use_up_the_tries() {
    let rt = runtime();
    create(&rt).await;
    CRASH.set(Some(Crash::At("index: segment built")));
    add(&rt, &[json!({ "id": "n1", "body": "kestrel" })]).await;
    for _ in 0..20 {
        assert!(crate::indexing::run(rt.ctx(), IndexBatches { index: "notes".into() }).await.is_err());
    }
    CRASH.take();
    settle(&rt).await;
    let i = info(&rt).await;
    assert_eq!((i.applied, i.set_aside, i.documents), (1, vec![], 1));
}

/// Random changes while indexers, mergers and clean-ups run at the same time.
#[tokio::test]
async fn races_always_end_in_the_right_version() {
    for seed in 0..12 {
        let rt = LocalRuntime::builder(crate::app()).chaos(true).build().unwrap();
        create(&rt).await;
        let mut r = Random(seed);
        TURNS.set(Some(Random(seed + 1000)));
        let mut expected: BTreeMap<String, usize> = BTreeMap::new();
        for round in 0..25 {
            let mut put = BTreeMap::new();
            for _ in 0..r.below(5) {
                put.insert(format!("d{}", r.below(30)), ());
            }
            let delete: BTreeSet<_> = (0..1 + r.below(3)).map(|_| format!("d{}", r.below(30))).filter(|d| !put.contains_key(d)).collect();
            if put.is_empty() && delete.is_empty() {
                continue;
            }
            let mut docs: Vec<_> = put.keys().map(|id| json!({ "id": id, "title": format!("r{round}"), "body": "kestrel" })).collect();
            let mut delete_list: Vec<_> = delete.iter().map(|id| json!(id)).collect();
            if seed % 2 == 1 {
                docs.iter_mut().for_each(|d| d["version"] = json!(round));
                delete_list = delete.iter().map(|id| json!({ "id": id, "version": round })).collect();
            }
            let run = |ctx: Ctx| async move { crate::indexing::run(&ctx, IndexBatches { index: "notes".into() }).await };
            let merge = |ctx: Ctx| async move { crate::upkeep::merge(&ctx, "notes").await };
            let clean = |ctx: Ctx| async move { crate::upkeep::clean(&ctx, "notes").await };
            let c = || rt.ctx().clone();
            let (_, a, b, d, e, f) = futures::join!(send(&rt, json!({ "put": docs, "delete": delete_list })), run(c()), merge(c()), run(c()), merge(c()), clean(c()));
            a.and(b).and(d).and(e).and(f).unwrap();
            expected.extend(put.into_keys().map(|id| (id, round)));
            delete.iter().for_each(|id| _ = expected.remove(id));
        }
        rt.drain().await.unwrap();
        TURNS.set(None);
        let found: Vec<_> = find(&rt, json!({ "limit": 100 })).await.into_iter().map(|h| (h.id, h.fields["title"].clone())).collect();
        let mut wanted: Vec<_> = expected.into_iter().map(|(id, n)| (id, json!(format!("r{n}")))).collect();
        wanted.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(found, wanted, "seed {seed}");
        let i = info(&rt).await;
        assert_eq!((i.documents as usize, i.set_aside.len()), (wanted.len(), 0), "seed {seed}");
        assert!(rt.dead_letters().unwrap().is_empty());
    }
}

/// A merge that finishes after a batch deleted some of its documents.
#[tokio::test]
async fn deletes_during_a_merge_are_kept() {
    let rt = runtime();
    create(&rt).await;
    CRASH.set(Some(Crash::At("merge: segment built")));
    for b in 0..4 {
        add(&rt, &[json!({ "id": format!("a{b}"), "body": "kestrel" }), json!({ "id": format!("b{b}"), "body": "kestrel" })]).await;
        let _ = rt.drain().await;
    }
    CRASH.take();
    assert_eq!(info(&rt).await.segments, 4);
    interrupt(crate::upkeep::merge(rt.ctx(), "notes"), "merge: segment uploaded", async {
        change(&rt, &[json!({ "id": "a1", "body": "swallow" })], &["b2"]).await;
        index(&rt).await;
    })
    .await
    .unwrap();
    let m = current(&rt).await;
    assert_eq!(m.segments.iter().map(|s| (s.documents, s.deleted())).collect::<Vec<_>>(), [(1, 0), (8, 2)]);
    assert_eq!(ids(&rt, "kestrel").await, ["a0", "a2", "a3", "b0", "b1", "b3"]);
    assert_eq!(ids(&rt, "swallow").await, ["a1"]);
}

#[tokio::test]
async fn an_old_version_stays_searchable_for_an_hour() {
    let rt = runtime();
    create(&rt).await;
    add(&rt, &[json!({ "id": "n1", "body": "kestrel" }), json!({ "id": "n2", "body": "kestrel" })]).await;
    rt.drain().await.unwrap();
    change(&rt, &[], &["n2"]).await;
    rt.drain().await.unwrap();
    let old = current(&rt).await;
    // what counts is when a file was unlisted, not its age
    settle(&rt).await;
    rt.advance(2.hours());
    for b in 0..5 {
        change(&rt, &[json!({ "id": format!("m{b}"), "body": "kestrel" })], &["n1"]).await;
        rt.drain().await.unwrap();
    }
    assert!(listed(&old).is_disjoint(&listed(&current(&rt).await)));
    let request = serde_json::from_value(json!({ "query": "kestrel" })).unwrap();
    let search = || async { crate::searching::search(rt.ctx(), "notes", &old, &request).await.map(|h| h.len()) };

    rt.advance(50.minutes());
    rt.tick("clean_all").await.unwrap();
    rt.drain().await.unwrap();
    assert_eq!(search().await.unwrap(), 1);
    clean_up(&rt).await;
    assert!(search().await.is_err());
    assert_eq!(stored(&rt).await, listed(&current(&rt).await));
    assert_eq!(ids(&rt, "kestrel").await.len(), 5);
}

/// A merge can win against an indexer many times. That says nothing about the batch either.
#[tokio::test]
async fn a_lost_race_does_not_count_as_a_try() {
    let rt = runtime();
    create(&rt).await;
    CRASH.set(Some(Crash::At("merge: segment built")));
    for b in 0..4 {
        add(&rt, &[json!({ "id": format!("a{b}"), "body": "kestrel" })]).await;
        let _ = rt.drain().await;
    }
    CRASH.take();
    add(&rt, &[json!({ "id": "last", "body": "kestrel" })]).await;
    interrupt(index(&rt), "index: segment uploaded", async {
        crate::upkeep::merge(rt.ctx(), "notes").await.unwrap();
        rt.advance(40.seconds());
    })
    .await;
    assert_eq!(ids(&rt, "kestrel").await.len(), 5);
    let trial = rt.ctx().table::<Record>().get(&Record::item("notes", TRIAL)).await.unwrap().unwrap();
    assert!(matches!(trial.data, Data::Trial(Trial { sequence: 5, tries: 1, .. })), "{:?}", trial.data);
}

/// Clean-up between uploading a file and listing it.
#[tokio::test]
async fn clean_up_keeps_files_that_are_about_to_be_used() {
    let rt = runtime();
    create(&rt).await;
    add(&rt, &[json!({ "id": "n1", "body": "kestrel" })]).await;
    interrupt(index(&rt), "index: segment uploaded", async { crate::upkeep::clean(rt.ctx(), "notes").await.unwrap() }).await;
    assert_eq!(ids(&rt, "kestrel").await, ["n1"]);
}

/// Merged segments may be old, but searches that began before the merge still read them.
#[tokio::test]
async fn merged_segments_stay_for_an_hour() {
    let rt = runtime();
    create(&rt).await;
    CRASH.set(Some(Crash::At("merge: segment built")));
    for b in 0..4 {
        add(&rt, &[json!({ "id": format!("a{b}"), "body": "kestrel" })]).await;
        settle(&rt).await;
    }
    CRASH.take();
    let old = current(&rt).await;
    rt.advance(5.hours());
    crate::upkeep::merge(rt.ctx(), "notes").await.unwrap();
    assert_eq!((old.segments.len(), info(&rt).await.segments), (4, 1));

    rt.advance(50.minutes());
    crate::upkeep::clean(rt.ctx(), "notes").await.unwrap();
    assert!(stored(&rt).await.is_superset(&listed(&old)));
    rt.advance(20.minutes());
    crate::upkeep::clean(rt.ctx(), "notes").await.unwrap();
    assert_eq!(stored(&rt).await, listed(&current(&rt).await));
}

/// Another app may deliver a call again after newer changes.
#[tokio::test]
async fn a_repeated_call_changes_nothing() {
    let rt = runtime();
    create(&rt).await;
    let send = |id: &'static str, version: &'static str| {
        let req = json!({ "put": [{ "id": "n1", "body": version }] });
        rt.call(RawRequest::post("/indexes/notes/documents").header("rondine-call-id", id).json(&req))
    };
    let sequence = |r: RawResponse| r.body_json::<Accepted>().unwrap().sequence;
    // the same call twice at once, while others are accepted
    TURNS.set(Some(Random(3)));
    let (a, b, c) = futures::join!(send("one", "old"), send("one", "old"), send("two", "other"));
    TURNS.set(None);
    let (a, b, c) = (sequence(a), sequence(b), sequence(c));
    assert_eq!((a, a + c), (b, 3));
    assert_eq!(sequence(send("three", "new").await), 3);
    assert_eq!(sequence(send("one", "old").await), a);
    rt.drain().await.unwrap();
    assert_eq!((ids(&rt, "new").await.len(), ids(&rt, "old").await.len(), info(&rt).await.accepted), (1, 0, 3));
    assert_eq!(send("", "x").await.status.as_u16(), 400);

    clean_up(&rt).await;
    let rows = rt.ctx().table::<Record>().query(Record::partition(&"notes".to_string())).sort_key(SortKey::begins_with(CALL_PREFIX)).await.unwrap();
    assert!(rows.items.is_empty());
    assert_eq!(stored(&rt).await, listed(&current(&rt).await));
}

/// Another Rondine app uses Gheppio through `ctx.app`, both waiting for answers and sending later.
#[tokio::test]
async fn another_app_calls_gheppio() {
    let gheppio = runtime();
    let notes = LocalRuntime::builder(App::new("notes").calls("gheppio"))
        .manual_clock(Timestamp::from_millis(1_800_000_000_000))
        .called_app("gheppio", gheppio.clone())
        .build()
        .unwrap();
    let app = || notes.ctx().app("gheppio");
    let fields = json!({ "fields": { "body": { "type": "text" } } });
    app().put("/indexes/notes").json(&fields).await.unwrap().error_for_status().unwrap();

    // accepted, but the answer gets lost, so Rondine delivers the call again
    let put = |body: &str| json!({ "put": [{ "id": "n1", "body": body }] });
    app().post("/indexes/notes/documents").json(&put("kestrel")).send_later().await.unwrap();
    CRASHED.take();
    CRASH.set(Some(Crash::At("accept: batch noted")));
    notes.drain().await.unwrap();
    CRASH.take();
    assert_eq!(CRASHED.take(), ["accept: batch noted"]);
    assert_eq!(info(&gheppio).await.accepted, 1);

    // a newer change overtakes the second delivery, and stays
    let res = app().post("/indexes/notes/documents").json(&put("falcon")).await.unwrap().error_for_status().unwrap();
    let newest = res.json::<Accepted>().unwrap().sequence;
    notes.advance(1.hours());
    notes.drain().await.unwrap();
    assert!(notes.dead_letters().unwrap().is_empty());
    gheppio.drain().await.unwrap();
    assert_eq!((newest, info(&gheppio).await.accepted), (2, 2));

    let search = |query: &'static str| {
        let call = app().post("/indexes/notes/search").json(&json!({ "query": query, "at_least": newest }));
        async move { call.await.unwrap().error_for_status().unwrap().json::<SearchResponse>().unwrap().hits.len() }
    };
    assert_eq!((search("falcon").await, search("kestrel").await), (1, 0));
}

/// Changes with and without versions, in any order, against a simple model that applies them one by one.
#[tokio::test]
async fn an_older_version_never_wins() {
    #[derive(Default)]
    struct State {
        version: Option<u64>,
        title: Option<String>,
    }
    let (mut ignored, mut kept_deleted, mut merges) = (0, 0, 0);
    for seed in 0..15 {
        let rt = runtime();
        create(&rt).await;
        let mut r = Random(seed);
        let mut model: BTreeMap<String, State> = BTreeMap::new();
        for n in 0..60 {
            let (mut put, mut delete, mut seen) = (vec![], vec![], BTreeSet::new());
            for _ in 0..1 + r.below(4) {
                let id = format!("d{}", r.below(8));
                if !seen.insert(id.clone()) {
                    continue;
                }
                // mostly newer ones, but many arrive late or twice
                let version = (r.below(8) > 0).then(|| (n + r.below(20)) as u64);
                let title = (r.below(3) > 0).then(|| format!("t{n}"));
                match (&title, version) {
                    (Some(t), Some(v)) => put.push(json!({ "id": id, "title": t, "version": v })),
                    (Some(t), None) => put.push(json!({ "id": id, "title": t })),
                    (None, Some(v)) => delete.push(json!({ "id": id, "version": v })),
                    (None, None) => delete.push(json!(id)),
                }
                let state = model.entry(id).or_default();
                if version.is_some() && state.version >= version {
                    ignored += 1;
                    kept_deleted += (state.title.is_none() && title.is_some()) as u32;
                } else {
                    *state = State { version, title };
                }
            }
            send(&rt, json!({ "put": put, "delete": delete })).await;
            // sometimes one batch per run, sometimes many
            if r.below(3) == 0 {
                rt.drain().await.unwrap();
                let found: Vec<_> = find(&rt, json!({ "limit": 100 })).await.into_iter().map(|h| (h.id, h.fields["title"].clone())).collect();
                let wanted: Vec<_> = model.iter().filter_map(|(id, s)| Some((id.clone(), json!(s.title.clone()?)))).collect();
                assert_eq!(found, wanted, "seed {seed}, batch {n}");
                merges += current(&rt).await.segments.iter().any(|s| s.documents > 4) as u32;
            }
        }
    }
    assert!(ignored > 300 && kept_deleted > 50 && merges > 5, "the test does too little: {ignored}, {kept_deleted}, {merges}");
}

#[tokio::test]
async fn versioned_deletes_are_remembered_for_a_day() {
    let rt = runtime();
    create(&rt).await;
    let put = |version: u64| json!({ "put": [{ "id": "n1", "version": version, "body": "kestrel" }] });
    send(&rt, json!({ "delete": [{ "id": "n1", "version": 7 }] })).await; // before the document arrives
    rt.drain().await.unwrap();
    rt.advance(23.hours());
    rt.tick("clean_all").await.unwrap();
    send(&rt, put(6)).await;
    rt.drain().await.unwrap();
    assert_eq!((ids(&rt, "kestrel").await.len(), current(&rt).await.removed.is_some()), (0, true));

    rt.advance(2.hours());
    send(&rt, json!({ "put": [{ "id": "other" }] })).await;
    rt.drain().await.unwrap();
    assert_eq!(current(&rt).await.removed, None);
    clean_up(&rt).await;
    assert_eq!(stored(&rt).await, listed(&current(&rt).await));
    send(&rt, put(6)).await;
    rt.drain().await.unwrap();
    assert_eq!(ids(&rt, "kestrel").await, ["n1"]);
}

/// Replaced documents stay in their segment until a merge, but their versions no longer count.
#[tokio::test]
async fn a_change_without_a_version_forgets_the_old_one() {
    let rt = runtime();
    create(&rt).await;
    // enough others that the first segment isn't rewritten at once
    let filler = |n: u32| json!({ "id": format!("filler{n}"), "body": "swallow" });
    for put in [
        json!([filler(1), filler(2), filler(3), { "id": "n1", "body": "one", "version": 7 }]),
        json!([{ "id": "n1", "body": "two" }]),
        json!([{ "id": "n1", "body": "three", "version": 6 }]),
    ] {
        send(&rt, json!({ "put": put })).await;
        rt.drain().await.unwrap();
    }
    assert_eq!(ids(&rt, "three").await, ["n1"]);
    assert!(current(&rt).await.segments.iter().any(|s| (s.documents, s.deleted()) == (4, 1)));
}

/// An indexer that read the manifest earlier may still need the replaced file.
#[tokio::test]
async fn an_old_file_of_deletions_stays_for_an_hour() {
    let rt = runtime();
    create(&rt).await;
    let delete = |id: &str| json!({ "delete": [{ "id": id, "version": 1 }] });
    send(&rt, delete("a")).await;
    settle(&rt).await;
    let old = removed_path("notes", current(&rt).await.removed.unwrap());
    rt.advance(2.hours());
    send(&rt, delete("b")).await;
    rt.drain().await.unwrap();
    crate::upkeep::clean(rt.ctx(), "notes").await.unwrap();
    assert!(stored(&rt).await.contains(&old));
    clean_up(&rt).await;
    assert_eq!(stored(&rt).await, listed(&current(&rt).await));
}
