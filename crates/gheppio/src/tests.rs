//! The tests of step 1 (DESIGN.md, section 13), against Rondine's local runtime.

mod groups;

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
    /// Once, at this step.
    Once(&'static str),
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
        Some(Crash::Once(at)) if *at == name => {
            *c = None;
            true
        }
        Some(Crash::Once(_)) => false,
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
    let work = async {
        let out = work.await;
        assert!(REACHED.get(), "the work ended before `{at}`");
        out
    };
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
    crate::model::find(rt.ctx(), "notes").await.unwrap().1
}

/// The index that has the name now.
async fn notes(rt: &LocalRuntime) -> Index {
    crate::model::find(rt.ctx(), "notes").await.unwrap().0
}

async fn stored(rt: &LocalRuntime) -> BTreeSet<String> {
    let list = rt.ctx().bucket::<Files>().list("notes/", None).await.unwrap();
    assert!(list.cursor.is_none());
    list.items.into_iter().map(|b| b.key).collect()
}

/// Exactly the files that the manifest lists.
fn listed(m: &Manifest) -> BTreeSet<String> {
    m.files(&Index { name: "notes".into(), id: m.id })
}

/// Runs the hourly clean-up when everything unused is old enough.
async fn clean_up(rt: &LocalRuntime) {
    rt.advance(2.hours());
    rt.tick("clean_all").await.unwrap();
    settle(rt).await;
}

async fn index(rt: &LocalRuntime) {
    index_as(rt, rt.ctx().ulid()).await.unwrap();
}

async fn index_as(rt: &LocalRuntime, chain: Ulid) -> Result<()> {
    crate::indexing::run(rt.ctx(), IndexBatches { index: notes(rt).await, chain }).await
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
        (json!({ "query": "a b c d e f g h i j k l m n o p q r s t u" }), 413),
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
        let rows: Vec<_> = rows.items.iter().map(|r| r.item.rsplit('/').next().unwrap()).filter(|i| *i != TRIAL).collect();
        assert_eq!(rows, [COUNTER, MANIFEST], "{at}");
    }
    let all = ["accept: batch noted", "accept: file written", "clean up: abandoned file deleted", "clean up: file deleted", "clean up: retired files deleted",
        "index: deletes uploaded", "index: hold given up", "index: manifest replaced", "index: nothing waits", "index: segment built", "index: segment uploaded", "index: started",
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
    let rows = rt.ctx().table::<Record>().query(Record::partition(&"notes".to_string())).sort_key(SortKey::begins_with(&notes(&rt).await.item(BATCH_PREFIX))).await.unwrap();
    let Data::Batch(second) = &rows.items[1].data else { panic!() };
    let path = batch_path(&notes(&rt).await, second.file);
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

/// A message can be delivered many times in a row, which must not make a healthy batch look bad.
#[tokio::test]
async fn many_handlers_do_not_use_up_the_tries() {
    let rt = runtime();
    create(&rt).await;
    CRASH.set(Some(Crash::At("index: segment built")));
    add(&rt, &[json!({ "id": "n1", "body": "kestrel" })]).await;
    let chain = rt.ctx().ulid();
    for _ in 0..20 {
        assert!(index_as(&rt, chain).await.is_err());
    }
    CRASH.take();
    settle(&rt).await;
    rt.tick("requeue_waiting").await.unwrap(); // `chain` was never a real message, so nothing repeats it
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
            // the same chain, so that both index at once, as when a hold ends too early
            let chain = rt.ctx().ulid();
            let run = |ctx: Ctx| async move {
                let chain = if round % 2 == 0 { chain } else { ctx.ulid() };
                crate::indexing::run(&ctx, IndexBatches { index: crate::model::find(&ctx, "notes").await?.0, chain }).await
            };
            let merge = |ctx: Ctx| async move { crate::upkeep::merge(&ctx, &crate::model::find(&ctx, "notes").await?.0).await };
            let clean = |ctx: Ctx| async move { crate::upkeep::clean(&ctx, &crate::model::find(&ctx, "notes").await?.0).await };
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
    interrupt(crate::upkeep::merge(rt.ctx(), &notes(&rt).await), "merge: segment uploaded", async {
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
    let search = || async { crate::searching::search(rt.ctx(), &notes(&rt).await, &old, &request).await.map(|h| h.len()) };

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
        crate::upkeep::merge(rt.ctx(), &notes(&rt).await).await.unwrap();
        rt.advance(40.seconds());
    })
    .await;
    assert_eq!(ids(&rt, "kestrel").await.len(), 5);
    let trial = rt.ctx().table::<Record>().get(&Record::item(&notes(&rt).await, TRIAL)).await.unwrap().unwrap();
    assert!(matches!(trial.data, Data::Trial(Trial { sequence: 5, tries: 1, .. })), "{:?}", trial.data);
}

/// Clean-up between uploading a file and listing it.
#[tokio::test]
async fn clean_up_keeps_files_that_are_about_to_be_used() {
    let rt = runtime();
    create(&rt).await;
    add(&rt, &[json!({ "id": "n1", "body": "kestrel" })]).await;
    interrupt(index(&rt), "index: segment uploaded", async { crate::upkeep::clean(rt.ctx(), &notes(&rt).await).await.unwrap() }).await;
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
    crate::upkeep::merge(rt.ctx(), &notes(&rt).await).await.unwrap();
    assert_eq!((old.segments.len(), info(&rt).await.segments), (4, 1));

    rt.advance(50.minutes());
    crate::upkeep::clean(rt.ctx(), &notes(&rt).await).await.unwrap();
    assert!(stored(&rt).await.is_superset(&listed(&old)));
    rt.advance(20.minutes());
    crate::upkeep::clean(rt.ctx(), &notes(&rt).await).await.unwrap();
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
    let rows = rt.ctx().table::<Record>().query(Record::partition(&"notes".to_string())).sort_key(SortKey::begins_with(&notes(&rt).await.item(CALL_PREFIX))).await.unwrap();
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
    let old = removed_path(&notes(&rt).await, current(&rt).await.removed.unwrap());
    rt.advance(2.hours());
    send(&rt, delete("b")).await;
    rt.drain().await.unwrap();
    crate::upkeep::clean(rt.ctx(), &notes(&rt).await).await.unwrap();
    assert!(stored(&rt).await.contains(&old));
    clean_up(&rt).await;
    assert_eq!(stored(&rt).await, listed(&current(&rt).await));
}

thread_local! {
    /// When set, the small model is used instead of the fake one.
    static MODEL_FILE: Cell<Option<crate::embedder::File>> = const { Cell::new(None) };
    static NO_MODEL: Cell<bool> = const { Cell::new(false) };
    static EMBEDDED: Cell<usize> = const { Cell::new(0) };
}

pub fn model_file() -> Option<crate::embedder::File> {
    MODEL_FILE.get()
}

pub fn fake_model_is_there() -> Result<()> {
    if NO_MODEL.get() { Err(Error::unavailable("no model")) } else { Ok(()) }
}

/// A model that finds texts alike if they have words in common.
fn fake_vector(text: &str) -> Vec<f32> {
    let mut v = vec![0.01f32; 384];
    for w in text.to_lowercase().split_whitespace() {
        let mut r = Random(w.bytes().fold(7, |h, b| h * 31 + b as u64));
        (0..20).for_each(|_| v[r.below(384)] += 1.0);
    }
    let length = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter().map(|x| x / length).collect()
}

pub fn fake_embed(text: &str) -> Result<crate::embedder::Embedded> {
    fake_model_is_there()?;
    if text.contains("poison") {
        return Err(Error::internal("the model fails on this"));
    }
    EMBEDDED.set(EMBEDDED.get() + 1);
    let tokens = text.split_whitespace().count();
    Ok(crate::embedder::Embedded { vector: fake_vector(text), tokens: tokens * 100, cut: tokens > 512 })
}

async fn create_with_meaning(rt: &LocalRuntime) {
    let req = json!({
        "fields": { "title": { "type": "text", "stored": true }, "body": { "type": "text" }, "owner": { "type": "keyword" } },
        "meaning": { "fields": ["title", "body"] },
    });
    call(rt, RawRequest::put("/indexes/notes").json(&req), 200).await;
}

/// The model's parts are in the bucket as far as `fetch_model` is concerned.
fn runtime_with_meaning() -> LocalRuntime {
    let builder = LocalRuntime::builder(crate::app()).manual_clock(Timestamp::from_millis(1_800_000_000_000));
    builder.fetch_handler(|_| async { Err(Error::unavailable("no network in tests")) }).build().unwrap()
}

async fn matching(rt: &LocalRuntime, by: &str, query: &str, more: Value) -> Vec<Hit> {
    let mut req = json!({ "query": query, "match": by, "limit": 100 });
    req.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    find(rt, req).await
}

fn names(hits: &[Hit]) -> Vec<&str> {
    hits.iter().map(|h| h.id.as_str()).collect()
}

#[tokio::test]
async fn search_by_meaning() {
    let rt = runtime_with_meaning();
    create_with_meaning(&rt).await;
    add(&rt, &[
        json!({ "id": "n1", "title": "kestrel hover field", "body": "wing", "owner": "ada" }),
        json!({ "id": "n2", "title": "kestrel nest", "body": "egg tree", "owner": "bob" }),
        json!({ "id": "n3", "title": "invoice", "owner": "ada" }),
        json!({ "id": "n4", "owner": "ada" }), // nothing to read
    ]).await;
    index(&rt).await;
    let waiting = |r: &RawResponse| r.body_json::<SearchResponse>().unwrap().without_vector;
    let search = |by: &'static str| RawRequest::post("/indexes/notes/search").json(&json!({ "query": "hover field", "match": by }));
    let before = call(&rt, search("both"), 200).await;
    assert_eq!((waiting(&before), names(&before.body_json::<SearchResponse>().unwrap().hits)), (Some(3), vec!["n1"]), "words don't wait");
    settle(&rt).await;
    assert_eq!(waiting(&call(&rt, search("meaning"), 200).await), Some(0));
    assert_eq!(waiting(&call(&rt, search("words"), 200).await), None);

    let hits = matching(&rt, "meaning", "hover field wing", json!({})).await;
    assert_eq!((names(&hits)[0], hits.len()), ("n1", 3));
    assert!(hits[0].score > 0.7 && hits[0].score < 1.001 && hits[0].fields["title"] == "kestrel hover field", "{hits:?}");
    assert_eq!(names(&matching(&rt, "meaning", "hover field", json!({ "filter": { "owner": "bob" } })).await), ["n2"]);
    assert_eq!(names(&matching(&rt, "meaning", "kestrel -egg", json!({ "limit": 1 })).await), ["n1"]);
    assert_eq!(names(&matching(&rt, "meaning", "egg tree -kes*", json!({})).await), ["n3"]);
    // found by both, then by meaning only
    let hits = matching(&rt, "both", "nest egg", json!({})).await;
    assert_eq!((names(&hits)[0], hits[0].score, hits.len()), ("n2", 2.0 / 61.0, 3));
    // nothing for the model to read
    assert_eq!(names(&matching(&rt, "both", "owner:ada -hover", json!({})).await), ["n3", "n4"]);
    for bad in [json!({ "match": "meaning" }), json!({ "match": "meaning", "query": "owner:ada" }), json!({ "match": "sound", "query": "x" })] {
        call(&rt, RawRequest::post("/indexes/notes/search").json(&bad), 400).await;
    }
    let long = vec!["word"; 30].join(" ");
    matching(&rt, "meaning", &long, json!({})).await;
    call(&rt, RawRequest::post("/indexes/notes/search").json(&json!({ "query": long })), 413).await;

    let i = info(&rt).await.meaning.unwrap();
    assert_eq!((i.waiting, i.cut, i.failed, i.model.as_str()), (0, 0, 0, "multilingual-e5-small-1"));
    call(&rt, RawRequest::put("/indexes/notes").json(&json!({ "fields": { "title": { "type": "text" } } })), 409).await;
    for fields in [json!([]), json!(["none"]), json!(["owner"]), json!(["title", "title"])] {
        let req = json!({ "fields": { "title": { "type": "text" }, "owner": { "type": "keyword" } }, "meaning": { "fields": fields } });
        call(&rt, RawRequest::put("/indexes/other").json(&req), 400).await;
    }
    let plain = json!({ "fields": { "title": { "type": "text" } } });
    call(&rt, RawRequest::put("/indexes/plain").json(&plain), 200).await;
    call(&rt, RawRequest::post("/indexes/plain/search").json(&json!({ "query": "x", "match": "both" })), 400).await;
}

/// The nearest documents must be those of a plain comparison with all, however they are stored.
#[tokio::test]
async fn nearest_equals_an_exact_comparison() {
    use crate::engine::vectors::{Query, Vector, Vectors, ROW};
    let (many, one) = (runtime_with_meaning(), runtime_with_meaning());
    create_with_meaning(&many).await;
    create_with_meaning(&one).await;
    let mut r = Random(11);
    let mut all: BTreeMap<String, (String, String)> = BTreeMap::new();
    for round in 0..30 {
        let mut put = BTreeMap::new();
        for _ in 0..12 {
            let n = 1 + r.below(5);
            put.insert(format!("d{:03}", r.below(250)), (r.words(n).join(" "), format!("o{}", r.below(if round % 2 == 0 { 3 } else { 60 }))));
        }
        let delete: Vec<String> = (0..3).map(|_| format!("d{:03}", r.below(250))).filter(|d| !put.contains_key(d)).collect();
        let docs: Vec<_> = put.iter().map(|(id, (t, o))| json!({ "id": id, "title": t, "owner": o })).collect();
        change(&many, &docs, &delete.iter().map(String::as_str).collect::<Vec<_>>()).await;
        if round % 3 != 0 {
            many.drain().await.unwrap();
        }
        all.extend(put);
        delete.iter().for_each(|d| _ = all.remove(d));
    }
    settle(&many).await;
    add(&one, &all.iter().map(|(id, (t, o))| json!({ "id": id, "title": t, "owner": o })).collect::<Vec<_>>()).await;
    settle(&one).await;
    assert!(info(&many).await.segments > 1);
    assert_eq!((info(&many).await.meaning.unwrap().waiting, info(&one).await.segments), (0, 1));

    for n in 0..120 {
        let words = 1 + r.below(4);
        let query = r.words(words).join(" ");
        let owner = (n % 3 != 0).then(|| format!("o{}", r.below(if n % 2 == 0 { 3 } else { 60 })));
        let limit = [1, 7, 100][r.below(3)];
        let q = Query::new(&fake_vector(&query));
        let mut expected = vec![];
        for (id, (text, o)) in &all {
            if owner.as_ref().is_none_or(|w| w == o) {
                let (mut v, mut bytes) = (Vectors::default(), vec![]);
                v.insert(0, [0; 16], Vector::new(&fake_vector(text), false));
                v.write(&mut bytes);
                q.compare(&bytes[..ROW], |_, score| expected.push((id.clone(), score)));
            }
        }
        expected.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected.truncate(limit);
        let filter = owner.map_or(json!({}), |o| json!({ "owner": o }));
        for rt in [&many, &one] {
            let hits = matching(rt, "meaning", &query, json!({ "limit": limit, "filter": filter })).await;
            assert_eq!(hits.into_iter().map(|h| (h.id, h.score)).collect::<Vec<_>>(), expected, "{query} {filter}");
        }
    }
}

#[tokio::test]
async fn a_text_is_embedded_once() {
    let rt = runtime_with_meaning();
    create_with_meaning(&rt).await;
    let doc = |n: usize, owner: &str| json!({ "id": format!("d{n}"), "title": format!("word{n}"), "owner": owner });
    for n in 0..4 {
        add(&rt, &[doc(n, "ada"), doc(n + 10, "ada")]).await;
        settle(&rt).await;
    }
    assert_eq!((EMBEDDED.get(), info(&rt).await.segments), (8, 1), "a merge embeds nothing");
    // another owner, the same text; and one new text
    add(&rt, &[doc(1, "bob"), doc(2, "bob"), json!({ "id": "d3", "title": "other" })]).await;
    settle(&rt).await;
    assert_eq!((EMBEDDED.get(), info(&rt).await.meaning.unwrap().waiting), (9, 0));
    EMBEDDED.set(0);
    assert_eq!(names(&matching(&rt, "meaning", "word2", json!({ "limit": 1 })).await), ["d2"]);
    assert_eq!(names(&matching(&rt, "meaning", "other", json!({ "limit": 1 })).await), ["d3"]);
    assert_eq!(matching(&rt, "meaning", "word3", json!({})).await.len(), 8);
}

#[tokio::test]
async fn a_text_the_model_fails_on_is_set_aside() {
    let rt = runtime_with_meaning();
    create_with_meaning(&rt).await;
    let docs: Vec<_> = (0..30).map(|n| json!({ "id": format!("d{n:02}"), "title": if n == 9 { "poison".into() } else { format!("word{n}") } })).collect();
    add(&rt, &docs).await;
    settle(&rt).await;
    let i = info(&rt).await.meaning.unwrap();
    assert_eq!((i.waiting, i.failed), (0, 1));
    assert_eq!(matching(&rt, "meaning", "word3", json!({})).await.len(), 29);
    assert_eq!(names(&matching(&rt, "words", "poison", json!({})).await), ["d09"]);
    assert!(rt.dead_letters().unwrap().iter().all(|d| d.queue == "fetch-model"));
}

#[tokio::test]
async fn documents_wait_for_the_model() {
    let rt = runtime_with_meaning();
    NO_MODEL.set(true);
    create_with_meaning(&rt).await;
    add(&rt, &[json!({ "id": "n1", "title": "kestrel" })]).await;
    settle(&rt).await;
    assert_eq!(ids(&rt, "kestrel").await, ["n1"]);
    let search = || RawRequest::post("/indexes/notes/search").json(&json!({ "query": "kestrel", "match": "both" }));
    call(&rt, search(), 503).await;
    assert_eq!(info(&rt).await.meaning.unwrap().waiting, 1);
    // all messages are used up; the hourly clean-up asks again
    settle(&rt).await;
    NO_MODEL.set(false);
    settle(&rt).await;
    assert_eq!(info(&rt).await.meaning.unwrap().waiting, 1);
    clean_up(&rt).await;
    let i = info(&rt).await.meaning.unwrap();
    assert_eq!((i.waiting, i.failed), (0, 0));
    call(&rt, search(), 200).await;
}

/// As `a_crash_after_any_step_loses_nothing`, for the steps that make vectors.
#[tokio::test]
async fn a_crash_loses_no_vector() {
    let mut steps = BTreeSet::new();
    for n in 0.. {
        assert!(n < 600, "the steps don't end");
        let rt = runtime_with_meaning();
        create_with_meaning(&rt).await;
        CRASHED.take();
        CRASH.set(Some(Crash::After(n)));
        let mut expected = BTreeMap::new();
        for b in 0..8 {
            let mut put: Vec<_> = (0..3).map(|i| (format!("a{b}{i}"), format!("w{b}{i}"))).collect();
            put.push(("same".into(), format!("v{b}")));
            let docs: Vec<_> = put.iter().map(|(id, t)| json!({ "id": id, "title": t })).collect();
            let gone = if b == 0 { "none".into() } else { format!("a{}0", b - 1) };
            let before = CRASHED.with_borrow(|c| c.len());
            let res = rt.call(RawRequest::post("/indexes/notes/documents").json(&json!({ "put": docs, "delete": [gone] }))).await;
            if res.status.as_u16() == 202 || CRASHED.with_borrow(|c| c[before..].contains(&"accept: batch noted")) {
                expected.remove(&gone);
                expected.extend(put);
            }
            if b % 3 != 0 {
                let _ = rt.drain().await;
            }
        }
        settle(&rt).await;
        clean_up(&rt).await;
        clean_up(&rt).await;
        let crashed = CRASHED.take();
        let Some(at) = crashed.first() else {
            assert!(CRASH.take().is_some());
            break;
        };
        steps.insert(*at);
        let i = info(&rt).await;
        let meaning = i.meaning.unwrap();
        assert_eq!((i.documents as usize, meaning.waiting, meaning.failed), (expected.len(), 0, 0), "after a crash at step {n}, `{at}`");
        let found = matching(&rt, "meaning", "x", json!({})).await;
        let found: BTreeMap<_, _> = found.iter().map(|h| (h.id.clone(), h.fields["title"].as_str().unwrap().to_string())).collect();
        assert_eq!(found, expected, "after a crash at step {n}, `{at}`");
        for (id, text) in &expected {
            assert_eq!(names(&matching(&rt, "meaning", text, json!({ "limit": 1 })).await), [id], "after a crash at step {n}, `{at}`");
        }
        assert!(rt.dead_letters().unwrap().iter().all(|d| d.queue == "fetch-model"));
        assert_eq!(stored(&rt).await, listed(&current(&rt).await), "after a crash at step {n}, `{at}`");
        let rows = rt.ctx().table::<Record>().query(Record::partition(&"notes".to_string())).await.unwrap();
        let rows: Vec<_> = rows.items.iter().map(|r| r.item.rsplit('/').next().unwrap()).filter(|i| *i != TRIAL).collect();
        assert_eq!(rows, [COUNTER, MANIFEST], "{at}");
    }
    for step in ["embed: started", "embed: hold given up", "embed: try noted", "embed: vectors made", "embed: vectors uploaded", "embed: manifest replaced"] {
        assert!(steps.contains(step), "never stopped at `{step}`");
    }
}

#[tokio::test]
async fn races_lose_no_vector() {
    for seed in 0..12 {
        let rt = LocalRuntime::builder(crate::app()).chaos(true).fetch_handler(|_| async { Err(Error::unavailable("no network")) }).build().unwrap();
        create_with_meaning(&rt).await;
        let mut r = Random(seed);
        TURNS.set(Some(Random(seed + 1000)));
        let mut expected: BTreeMap<String, String> = BTreeMap::new();
        for round in 0..20 {
            // few different texts, so that many documents share one
            let put: BTreeMap<_, _> = (0..1 + r.below(5)).map(|_| (format!("d{:02}", r.below(30)), format!("t{}", r.below(12)))).collect();
            let delete: BTreeSet<_> = (0..r.below(3)).map(|_| format!("d{:02}", r.below(30))).filter(|d| !put.contains_key(d)).collect();
            let docs: Vec<_> = put.iter().map(|(id, t)| json!({ "id": id, "title": t })).collect();
            let embed = |ctx: Ctx, share: u8| async move {
                let chain = ctx.ulid();
                crate::meaning::run(&ctx, EmbedTexts { index: crate::model::find(&ctx, "notes").await?.0, share, chain }).await
            };
            // the same chain, so that both index at once, as when a hold ends too early
            let chain = rt.ctx().ulid();
            let run = |ctx: Ctx| async move {
                let chain = if round % 2 == 0 { chain } else { ctx.ulid() };
                crate::indexing::run(&ctx, IndexBatches { index: crate::model::find(&ctx, "notes").await?.0, chain }).await
            };
            let merge = |ctx: Ctx| async move { crate::upkeep::merge(&ctx, &crate::model::find(&ctx, "notes").await?.0).await };
            let clean = |ctx: Ctx| async move { crate::upkeep::clean(&ctx, &crate::model::find(&ctx, "notes").await?.0).await };
            let c = || rt.ctx().clone();
            let (_, a, b, d, e, f, g) = futures::join!(
                send(&rt, json!({ "put": docs, "delete": delete })), run(c()), merge(c()), embed(c(), 0), embed(c(), (round % 4) as u8), clean(c()), run(c())
            );
            a.and(b).and(d).and(e).and(f).and(g).unwrap();
            expected.extend(put);
            delete.iter().for_each(|id| _ = expected.remove(id));
        }
        TURNS.set(None);
        for _ in 0..200 {
            rt.drain().await.unwrap();
            if info(&rt).await.meaning.unwrap().waiting == 0 {
                break;
            }
            // chains that were cut off above still hold their share
            for share in 0..4 {
                rt.ctx().table::<Record>().delete(&Record::item(&notes(&rt).await, &format!("{EMBEDDING_PREFIX}{share}"))).await.unwrap();
            }
            crate::meaning::queue(rt.ctx(), &notes(&rt).await, 0..4).await.unwrap();
        }
        let found = matching(&rt, "meaning", "x", json!({})).await;
        let found: BTreeMap<_, _> = found.iter().map(|h| (h.id.clone(), h.fields["title"].as_str().unwrap().to_string())).collect();
        assert_eq!(found, expected, "seed {seed}");
        for text in expected.values().collect::<BTreeSet<_>>() {
            let mut same: Vec<_> = expected.iter().filter(|(_, t)| *t == text).map(|(id, _)| id.as_str()).collect();
            same.sort();
            let hits = matching(&rt, "meaning", text, json!({ "limit": same.len() })).await;
            assert_eq!(names(&hits), same, "seed {seed}, `{text}`");
        }
    }
}

const TINY: &[u8] = include_bytes!("../../gheppio-embed/tests/tiny.rnem");

/// A real model file with a few words, fetched in parts and loaded by several requests at once.
#[tokio::test]
async fn the_model_file() {
    use gheppio_embed::{Kind, Model, Rows};
    use sha2::{Digest, Sha256};
    const PART: usize = 50_001; // words lie across the ends of parts
    let sums: Vec<&'static str> = TINY.chunks(PART).map(|c| &*Sha256::digest(c).iter().map(|b| format!("{b:02x}")).collect::<String>().leak()).collect();
    let loaded = Model::len_with(TINY, 200).unwrap();
    MODEL_FILE.set(Some(crate::embedder::File { name: "tiny", url: "https://example.com/tiny", size: TINY.len() as u64, loaded, part: PART as u64, sums: sums.leak() }));

    let fetches = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = fetches.clone();
    let rt = LocalRuntime::builder(crate::app())
        .manual_clock(Timestamp::from_millis(1_800_000_000_000))
        .fetch_handler(move |req| {
            let n = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                let range = req.headers["range"].to_str().unwrap().strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                let (from, to): (usize, usize) = (range.0.parse().unwrap(), range.1.parse().unwrap());
                let mut body = TINY[from..=to].to_vec();
                body[0] ^= (n == 2) as u8; // one arrives damaged
                Ok(rondine::fetch::FetchResponse { status: StatusCode::PARTIAL_CONTENT, headers: HeaderMap::new(), body: body.into() })
            }
        })
        .build()
        .unwrap();
    create_with_meaning(&rt).await;
    let texts = ["How do I pay an invoice?", "Come posso pagare una fattura?", "猫がソファで寝ています。", "القطة تنام"];
    add(&rt, &texts.iter().enumerate().map(|(i, t)| json!({ "id": format!("n{i}"), "title": t })).collect::<Vec<_>>()).await;
    settle(&rt).await;
    create_with_meaning(&rt).await; // asks for the parts again
    settle(&rt).await;
    assert_eq!(fetches.load(std::sync::atomic::Ordering::Relaxed), TINY.len().div_ceil(PART) + 1);

    // while segments are built, which takes the model out of memory
    TURNS.set(Some(Random(5)));
    let disturb = async {
        for _ in 0..20 {
            drop(crate::embedder::building());
            crate::step("disturb").await.unwrap();
        }
    };
    let all = futures::future::join_all(texts.iter().map(|t| crate::embedder::embed(rt.ctx(), t, Kind::Query)));
    let (all, _) = futures::join!(all, disturb);
    TURNS.set(None);
    let whole = Model::new(TINY.to_vec()).unwrap();
    for (text, e) in texts.iter().zip(all) {
        let v = whole.embed(&whole.tokens(text, Kind::Query), &Rows::new()).unwrap();
        assert_eq!(e.unwrap().vector[..v.len()], v, "{text}");
    }
    assert_eq!(matching(&rt, "meaning", texts[1], json!({})).await.len(), 4);
    assert_eq!(info(&rt).await.meaning.unwrap().waiting, 0);
    MODEL_FILE.set(None);
}

/// With the real model: `GHEPPIO_MODEL=file cargo test --release real_model -- --ignored --nocapture`.
/// Without the variable, it is fetched from where Gheppio fetches it.
#[tokio::test]
#[ignore]
async fn real_model() {
    MODEL_FILE.set(Some(crate::embedder::FILE));
    let mut builder = LocalRuntime::builder(crate::app()).manual_clock(Timestamp::from_millis(1_800_000_000_000));
    if let Some(path) = std::env::var_os("GHEPPIO_MODEL") {
        let file = Bytes::from(std::fs::read(path).unwrap());
        builder = builder.fetch_handler(move |req| {
            let range = req.headers["range"].to_str().unwrap()[6..].split_once('-').map(|(a, b)| a.parse().unwrap()..b.parse::<usize>().unwrap() + 1);
            let body = file.slice(range.unwrap());
            async move { Ok(rondine::fetch::FetchResponse { status: StatusCode::PARTIAL_CONTENT, headers: HeaderMap::new(), body }) }
        });
    }
    let rt = builder.build().unwrap();
    let start = std::time::Instant::now();
    create_with_meaning(&rt).await;
    rt.drain().await.unwrap();
    println!("model fetched in {:?}", start.elapsed());
    let texts = [
        ("hover", "Kestrels can stay in one place in the air while they look for mice."),
        ("pay", "Invoices can be settled by bank transfer or credit card within 30 days."),
        ("pasta", "Cuocere la pasta in abbondante acqua salata per nove minuti."),
        ("train", "Der Zug nach Berlin fährt um acht Uhr von Gleis drei ab."),
        ("backup", "The database is copied every night, and copies are kept for a week."),
        ("cat", "猫がソファで寝ています。"),
    ];
    add(&rt, &texts.map(|(id, t)| json!({ "id": id, "title": t }))).await;
    settle(&rt).await;
    let i = info(&rt).await.meaning.unwrap();
    assert_eq!((i.waiting, i.failed), (0, 0), "{:?}", rt.dead_letters());
    // the same order as comparing exact vectors, made with the whole model at once
    let whole = std::env::var_os("GHEPPIO_MODEL").map(|p| gheppio_embed::Model::new(std::fs::read(p).unwrap()).unwrap());
    for (query, best) in [
        ("birds that hover without moving", Some("hover")),
        ("how long do I boil spaghetti", Some("pasta")),
        ("when does the train leave", Some("train")),
        ("Come posso pagare una fattura?", None), // prefers the Italian text
        ("what happens if we lose our data", None),
        ("a sleeping animal at home", None),
    ] {
        let start = std::time::Instant::now();
        let hits = matching(&rt, "meaning", query, json!({})).await;
        println!("{query}: {:?} in {:?}", hits.iter().map(|h| (h.id.as_str(), h.score)).take(3).collect::<Vec<_>>(), start.elapsed());
        assert!(best.is_none_or(|b| hits[0].id == b), "{query}");
        if let Some(whole) = &whole {
            use gheppio_embed::{Kind, Rows};
            let vector = |t: &str, kind| whole.embed(&whole.tokens(t, kind), &Rows::new()).unwrap();
            let q = vector(query, Kind::Query);
            for h in &hits {
                let text = texts.iter().find(|t| t.0 == h.id).unwrap().1;
                let exact: f32 = q.iter().zip(vector(text, Kind::Passage)).map(|(a, b)| a * b).sum();
                assert!((exact - h.score).abs() < 0.002, "{query}: {} has {}, exactly {exact}", h.id, h.score);
            }
        }
    }
    MODEL_FILE.set(None);
}

async fn embed(rt: &LocalRuntime, share: u8, chain: Ulid) -> Result<()> {
    crate::meaning::run(rt.ctx(), EmbedTexts { index: notes(rt).await, share, chain }).await
}

/// A merge while vectors are made moves the texts to another segment. The work isn't wasted.
#[tokio::test]
async fn vectors_find_texts_that_a_merge_moved() {
    let rt = runtime_with_meaning();
    create_with_meaning(&rt).await;
    CRASH.set(Some(Crash::At("merge: segment built")));
    for b in 0..4 {
        add(&rt, &(0..4).map(|i| json!({ "id": format!("d{b}{i}"), "title": format!("w{b}{i}") })).collect::<Vec<_>>()).await;
        index(&rt).await;
    }
    CRASH.take();
    interrupt(embed(&rt, 0, rt.ctx().ulid()), "embed: vectors made", async { crate::upkeep::merge(rt.ctx(), &notes(&rt).await).await.unwrap() }).await.unwrap();
    let made = EMBEDDED.get();
    let i = info(&rt).await;
    assert!(made > 0);
    assert_eq!((i.segments, i.meaning.unwrap().waiting as usize), (1, 16 - made));
    settle(&rt).await;
    assert_eq!((EMBEDDED.get(), info(&rt).await.meaning.unwrap().waiting), (16, 0));
}

/// A message that finds its share taken does nothing, so the one that has it must look once more.
#[tokio::test]
async fn texts_that_arrive_at_the_last_moment_are_seen() {
    for share in 0..4 {
        let rt = runtime_with_meaning();
        create_with_meaning(&rt).await;
        rt.drain().await.unwrap();
        let chain = rt.ctx().ulid();
        let now = rt.now();
        let hold = Embedding { holder: chain, until: now + 5.minutes(), first: "".into(), tries: 0, began: now };
        rt.ctx().table::<Record>().put(&Record::embedding(&notes(&rt).await, now, share, hold)).await.unwrap();
        interrupt(embed(&rt, share, chain), "embed: started", async {
            add(&rt, &(0..20).map(|i| json!({ "id": format!("d{i}"), "title": format!("w{i}") })).collect::<Vec<_>>()).await;
            rt.drain().await.unwrap();
            assert!(info(&rt).await.meaning.unwrap().waiting > 0);
        })
        .await
        .unwrap();
        settle(&rt).await; // the shares take turns
        assert_eq!(info(&rt).await.meaning.unwrap().waiting, 0, "share {share}");
    }
}

/// While one handler indexes, the others leave at once and do none of its work.
#[tokio::test]
async fn one_handler_indexes_at_a_time() {
    let rt = runtime();
    create(&rt).await;
    add(&rt, &[json!({ "id": "n1", "body": "kestrel" })]).await;
    interrupt(index(&rt), "index: segment built", async {
        let before = stored(&rt).await;
        CRASH.set(Some(Crash::At("index: started")));
        for _ in 0..5 {
            index(&rt).await; // would fail if it began to work
        }
        CRASH.take();
        assert_eq!((stored(&rt).await, info(&rt).await.applied), (before, 0));
        // a batch that comes now is indexed by the first handler
        add(&rt, &[json!({ "id": "n2", "body": "kestrel" })]).await;
        index(&rt).await;
    })
    .await;
    assert_eq!(ids(&rt, "kestrel").await, ["n1", "n2"]);
}

/// A message that finds the index taken does nothing, so the handler that has it must look once more.
#[tokio::test]
async fn a_batch_that_arrives_at_the_last_moment_is_seen() {
    let rt = runtime();
    create(&rt).await;
    let this = notes(&rt).await;
    let hold = |holder, until| Record::new(&this, rt.now(), Data::Indexing(Indexing { holder, until }));
    let chain = rt.ctx().ulid();
    interrupt(index_as(&rt, chain), "index: nothing waits", async {
        assert!(rt.ctx().table::<Record>().get(&Record::item(&notes(&rt).await, INDEXING)).await.unwrap().is_some());
        add(&rt, &[json!({ "id": "n1", "body": "kestrel" })]).await;
        rt.drain().await.unwrap();
        assert_eq!(info(&rt).await.applied, 0);
    })
    .await
    .unwrap();
    rt.drain().await.unwrap();
    assert_eq!(ids(&rt, "kestrel").await, ["n1"]);

    // a handler that died keeps the others away only until its hold ends
    rt.ctx().table::<Record>().put(&hold(rt.ctx().ulid(), rt.now() + 2.minutes())).await.unwrap();
    add(&rt, &[json!({ "id": "n2", "body": "kestrel" })]).await;
    rt.drain().await.unwrap();
    assert_eq!(info(&rt).await.applied, 1);
    rt.advance(3.minutes());
    rt.tick("requeue_waiting").await.unwrap();
    rt.drain().await.unwrap();
    assert_eq!(ids(&rt, "kestrel").await, ["n1", "n2"]);
}

/// `a_crash_loses_no_vector` only sometimes merges segments that have vectors already.
#[tokio::test]
async fn a_crash_while_merging_vectors_loses_none() {
    let rt = runtime_with_meaning();
    create_with_meaning(&rt).await;
    CRASH.set(Some(Crash::At("merge: segment built")));
    for b in 0..4 {
        add(&rt, &(0..4).map(|i| json!({ "id": format!("d{b}{i}"), "title": format!("w{b}{i}") })).collect::<Vec<_>>()).await;
        settle(&rt).await;
    }
    let i = info(&rt).await;
    assert_eq!((i.segments, i.meaning.unwrap().waiting, EMBEDDED.get()), (4, 0, 16));

    CRASHED.take();
    CRASH.set(Some(Crash::At("merge: vectors uploaded")));
    assert!(crate::upkeep::merge(rt.ctx(), &notes(&rt).await).await.is_err());
    assert_eq!(CRASHED.take(), ["merge: vectors uploaded"]);
    CRASH.take();
    crate::upkeep::merge(rt.ctx(), &notes(&rt).await).await.unwrap();
    clean_up(&rt).await;
    let i = info(&rt).await;
    assert_eq!((i.segments, i.meaning.unwrap().waiting, EMBEDDED.get()), (1, 0, 16), "nothing is embedded again");
    for b in 0..4 {
        let (id, text) = (format!("d{b}2"), format!("w{b}2"));
        assert_eq!(names(&matching(&rt, "meaning", &text, json!({ "limit": 1 })).await), [id]);
    }
    assert_eq!(stored(&rt).await, listed(&current(&rt).await));
}

/// Messages that a cloud delivers together share the computing time of one run, so only one may use it.
#[tokio::test]
async fn one_share_at_a_time_in_a_process() {
    let rt = runtime_with_meaning();
    create_with_meaning(&rt).await;
    add(&rt, &(0..20).map(|i| json!({ "id": format!("d{i}"), "title": format!("w{i}") })).collect::<Vec<_>>()).await;
    index(&rt).await;
    interrupt(embed(&rt, 0, rt.ctx().ulid()), "embed: try noted", async {
        for share in 1..4 {
            embed(&rt, share, rt.ctx().ulid()).await.unwrap();
        }
        assert_eq!(EMBEDDED.get(), 0);
    })
    .await
    .unwrap();
    let first = EMBEDDED.get();
    assert!(first > 0 && first < 20, "{first}");

    // a run that was killed keeps its turn only for a while
    std::mem::forget(crate::embedder::turn(rt.ctx().ulid(), rt.now(), std::time::Duration::from_secs(300)).unwrap());
    rt.drain().await.unwrap();
    assert_eq!(EMBEDDED.get(), first);
    settle(&rt).await;
    assert_eq!((EMBEDDED.get(), info(&rt).await.meaning.unwrap().waiting), (20, 0));
}

/// Deletes the index, as an app that repeats its call until it gets an answer. Returns whether it was there.
async fn delete_index(rt: &LocalRuntime, call: &str) -> bool {
    for _ in 0..5 {
        let res = rt.call(RawRequest::delete("/indexes/notes").header("rondine-call-id", call)).await;
        match res.status.as_u16() {
            204 => return true,
            404 => return false,
            status => assert!(status >= 500, "{status}"),
        }
    }
    panic!("the index can't be deleted");
}

/// Nothing is stored but what the current index uses, if there is one.
async fn only_the_current_index_is_left(rt: &LocalRuntime, exists: bool, when: &str) {
    for _ in 0..3 {
        clean_up(rt).await;
    }
    let files = if exists { listed(&current(rt).await) } else { BTreeSet::new() };
    assert_eq!(stored(rt).await, files, "{when}");
    let rows = rt.ctx().table::<Record>().query(Record::partition(&"notes".to_string())).limit(1000).await.unwrap();
    let rows: Vec<_> = rows.items.iter().map(|r| r.item.clone()).filter(|i| !i.ends_with(TRIAL)).collect();
    let expected = if exists { vec![notes(rt).await.item(COUNTER), MANIFEST.into()] } else { vec![] };
    assert_eq!(rows, expected, "{when}");
    assert!(rt.dead_letters().unwrap().iter().all(|d| d.queue == "fetch-model"), "{when}: {:?}", rt.dead_letters());
}

fn titles(names: impl IntoIterator<Item = String>) -> Vec<Value> {
    names.into_iter().map(|n| json!({ "id": n, "title": format!("kestrel {n}") })).collect()
}

#[tokio::test]
async fn a_deleted_index_is_gone_and_its_name_is_free() {
    let rt = runtime();
    call(&rt, RawRequest::delete("/indexes/notes"), 404).await;
    create(&rt).await;
    let old = notes(&rt).await;
    add(&rt, &[json!({ "id": "n1", "title": "kestrel" })]).await;
    rt.drain().await.unwrap();
    add(&rt, &[json!({ "id": "n2", "title": "kestrel" })]).await;
    call(&rt, RawRequest::delete("/indexes/notes"), 204).await;

    let search = || RawRequest::post("/indexes/notes/search").json(&json!({ "query": "kestrel" }));
    let documents = || RawRequest::post("/indexes/notes/documents").json(&json!({ "put": [{ "id": "n3" }] }));
    for req in [RawRequest::get("/indexes/notes"), RawRequest::delete("/indexes/notes"), search(), documents()] {
        call(&rt, req, 404).await;
    }
    // at once, with other fields
    let fields = json!({ "fields": { "title": { "type": "keyword" } } });
    call(&rt, RawRequest::put("/indexes/notes").json(&fields), 200).await;
    add(&rt, &[json!({ "id": "n4", "title": "swallow" })]).await;
    settle(&rt).await;
    assert_eq!(ids(&rt, "").await, ["n4"]);
    assert_eq!((info(&rt).await.accepted, info(&rt).await.documents), (1, 1));
    assert_eq!(stored(&rt).await, listed(&current(&rt).await), "removed without waiting for the hourly clean-up");
    only_the_current_index_is_left(&rt, true, "with a new index").await;
    call(&rt, RawRequest::delete("/indexes/notes"), 204).await;
    only_the_current_index_is_left(&rt, false, "without").await;

    // messages that were delayed for days
    for id in [old.id, rt.ctx().ulid()] {
        let old = Index { id, ..old.clone() };
        handle_batches(rt.ctx(), &old, rt.ctx().ulid()).await.unwrap();
        handle_merge(rt.ctx(), &old).await.unwrap();
        handle_texts(rt.ctx(), &old, 0, rt.ctx().ulid()).await.unwrap();
        crate::upkeep::remove(rt.ctx(), RemoveIndex { index: old }).await.unwrap();
    }
    only_the_current_index_is_left(&rt, false, "after late messages").await;
}

#[tokio::test]
async fn a_repeated_delete_spares_a_new_index() {
    let rt = runtime();
    create(&rt).await;
    assert!(delete_index(&rt, "c1").await);
    create(&rt).await;
    add(&rt, &titles(["a".into()])).await;
    assert!(delete_index(&rt, "c1").await);
    settle(&rt).await;
    assert_eq!(ids(&rt, "kestrel").await, ["a"]);
    assert!(delete_index(&rt, "c2").await);
    assert!(delete_index(&rt, "c1").await, "still remembered");
    assert!(!delete_index(&rt, "c3").await);

    // two requests that both saw the first index, and a new one before the second goes on
    create(&rt).await;
    let slow = rt.call(RawRequest::delete("/indexes/notes"));
    let res = interrupt(slow, "delete: index read", async {
        call(&rt, RawRequest::delete("/indexes/notes"), 204).await;
        create(&rt).await;
    })
    .await;
    assert_eq!(res.status.as_u16(), 204);
    assert_eq!(info(&rt).await.documents, 0);
}

/// Stops the work after every step of a deletion, with and without a new index of the same name.
#[tokio::test]
async fn a_crash_while_deleting_leaves_nothing() {
    let mut steps = BTreeSet::new();
    for again in [false, true] {
        // the number of steps varies by one, so counting alone may miss the last one
        let mut last = false;
        for n in 0.. {
            assert!(n < 200, "the steps don't end");
            let rt = runtime_with_meaning();
            create_with_meaning(&rt).await;
            for b in 0..5 {
                add(&rt, &titles((0..3).map(|i| format!("old{b}{i}")))).await;
                if b < 4 {
                    rt.drain().await.unwrap();
                }
            }
            CRASHED.take();
            CRASH.set(Some(if last { Crash::Once("remove: call forgotten") } else { Crash::After(n) }));
            assert!(delete_index(&rt, "c1").await);
            if again {
                create_with_meaning(&rt).await;
            }
            for _ in 0..4 {
                rt.drain().await.unwrap();
                rt.advance(61.seconds());
            }
            for _ in 0..3 {
                rt.advance(2.hours());
                let _ = rt.tick("clean_all").await;
                settle(&rt).await;
            }
            let at = CRASHED.take().first().copied();
            let ended = CRASH.take().is_some();
            if again {
                add(&rt, &titles(["new".into()])).await;
                settle(&rt).await;
                assert_eq!(names(&matching(&rt, "both", "kestrel", json!({})).await), ["new"], "{at:?}");
            }
            only_the_current_index_is_left(&rt, again, &format!("after a crash at step {n}, {at:?}")).await;
            steps.extend(at);
            if last {
                break;
            }
            last = ended;
        }
    }
    for step in ["delete: index read", "delete: index deleted", "remove: file deleted", "remove: row deleted", "remove: call forgotten"] {
        assert!(steps.contains(step), "never stopped at `{step}`");
    }
}

// What the message handlers do.
async fn handle_batches(ctx: &Ctx, index: &Index, chain: Ulid) -> Result<()> {
    unless_deleted(ctx, index, crate::indexing::run(ctx, IndexBatches { index: index.clone(), chain }).await).await
}

async fn handle_merge(ctx: &Ctx, index: &Index) -> Result<()> {
    unless_deleted(ctx, index, crate::upkeep::merge(ctx, index).await).await
}

async fn handle_texts(ctx: &Ctx, index: &Index, share: u8, chain: Ulid) -> Result<()> {
    unless_deleted(ctx, index, crate::meaning::run(ctx, EmbedTexts { index: index.clone(), share, chain }).await).await
}

/// Work that began before the deletion ends after it, when a new index has the name.
#[tokio::test]
async fn work_for_a_deleted_index_does_not_reach_a_new_one() {
    let indexing = ["index: started", "index: try noted", "index: segment built", "index: deletes uploaded", "index: segment uploaded", "index: manifest replaced"];
    let merging = ["merge: segment built", "merge: segment uploaded", "merge: vectors uploaded", "merge: manifest replaced"];
    let embedding = ["embed: started", "embed: try noted", "embed: vectors made", "embed: vectors uploaded", "embed: manifest replaced"];
    let steps = indexing.iter().chain(&merging).chain(&embedding).chain(&["accept: file written", "accept: batch noted", "search: version read"]);
    for (n, at) in steps.enumerate() {
        for removed_first in [false, true] {
            let rt = runtime_with_meaning();
            create_with_meaning(&rt).await;
            CRASH.set(Some(Crash::At("merge: segment built")));
            for b in 0..4 {
                add(&rt, &titles((0..3).map(|i| format!("old{b}{i}")))).await;
                index(&rt).await;
            }
            CRASH.take();
            add(&rt, &titles(["old00".into(), "late".into()])).await;
            let old = notes(&rt).await;
            let (ctx, chain) = (rt.ctx().clone(), rt.ctx().ulid());
            let work = async {
                match n {
                    0..6 => handle_batches(&ctx, &old, chain).await.unwrap(),
                    6..10 => handle_merge(&ctx, &old).await.unwrap(),
                    10..15 => {
                        for share in 0..4 {
                            handle_texts(&ctx, &old, share, chain).await.unwrap();
                        }
                    }
                    15 | 16 => {
                        let res = rt.call(RawRequest::post("/indexes/notes/documents").json(&json!({ "put": titles(["old".into()]) }))).await;
                        assert_eq!(res.status.as_u16(), if n == 15 { 404 } else { 202 }, "{}", res.body_text());
                    }
                    _ => {
                        let res = rt.call(RawRequest::post("/indexes/notes/search").json(&json!({ "query": "kestrel" }))).await;
                        assert_eq!(res.status.as_u16(), if removed_first { 404 } else { 200 }, "{}", res.body_text());
                        assert!(!removed_first || res.body_text().contains("index `notes` not found"), "{}", res.body_text());
                    }
                }
            };
            interrupt(work, at, async {
                assert!(delete_index(&rt, "c1").await);
                if removed_first {
                    settle(&rt).await;
                }
                create_with_meaning(&rt).await;
                add(&rt, &titles(["new".into()])).await;
            })
            .await;
            settle(&rt).await;
            for by in ["words", "meaning"] {
                assert_eq!(names(&matching(&rt, by, "kestrel", json!({})).await), ["new"], "{by} after `{at}`");
            }
            only_the_current_index_is_left(&rt, true, at).await;
        }
    }
}

/// Deletes and creates an index at random while everything else goes on.
#[tokio::test]
async fn races_with_deletion_mix_no_indexes() {
    let mut deletions = 0;
    for seed in 0..12 {
        let rt = LocalRuntime::builder(crate::app())
            .manual_clock(Timestamp::from_millis(1_800_000_000_000))
            .chaos(true)
            .fetch_handler(|_| async { Err(Error::unavailable("no network")) })
            .build()
            .unwrap();
        create_with_meaning(&rt).await;
        let mut r = Random(seed);
        TURNS.set(Some(Random(seed + 1000)));
        let (mut sure, mut maybe) = (BTreeSet::new(), BTreeSet::new());
        for round in 0..25 {
            let new: Vec<_> = (0..1 + r.below(4)).map(|i| format!("d{round:02}{i}")).collect();
            let old = notes(&rt).await;
            let delete = r.below(4) == 0;
            let chain = rt.ctx().ulid();
            let send = async {
                let res = rt.call(RawRequest::post("/indexes/notes/documents").json(&json!({ "put": titles(new.clone()) }))).await;
                assert!([202, 404].contains(&res.status.as_u16()), "{}", res.body_text());
                res.status.as_u16() == 202
            };
            let replace = async {
                if delete {
                    assert!(delete_index(&rt, &format!("c{round}")).await);
                    create_with_meaning(&rt).await;
                }
            };
            let work = async {
                let ctx = rt.ctx();
                let (a, b, d, e, f) = futures::join!(
                    handle_batches(ctx, &old, chain),
                    handle_merge(ctx, &old),
                    handle_texts(ctx, &old, (round % 4) as u8, chain),
                    async { unless_deleted(ctx, &old, crate::upkeep::clean(ctx, &old).await).await },
                    crate::upkeep::remove(ctx, RemoveIndex { index: old.clone() }),
                );
                a.and(b).and(d).and(e).and(f).unwrap();
            };
            let (sent, _, _) = futures::join!(send, replace, work);
            if delete {
                deletions += 1;
                sure.clear();
                maybe = if sent { new.into_iter().collect() } else { BTreeSet::new() };
            } else {
                assert!(sent);
                sure.extend(new);
            }
        }
        TURNS.set(None);
        settle(&rt).await;
        let found: BTreeSet<_> = ids(&rt, "kestrel").await.into_iter().collect();
        assert!(sure.is_subset(&found), "seed {seed}: lost {:?}", sure.difference(&found));
        let foreign: Vec<_> = found.iter().filter(|f| !sure.contains(*f) && !maybe.contains(*f)).collect();
        assert!(foreign.is_empty(), "seed {seed}: from a deleted index {foreign:?}");
        only_the_current_index_is_left(&rt, true, &format!("seed {seed}")).await;
        assert_eq!(info(&rt).await.meaning.unwrap().waiting, 0, "seed {seed}");
    }
    assert!(deletions > 40, "{deletions}");
}
