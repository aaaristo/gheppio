//! The tests of step 1 (DESIGN.md, section 13), against Rondine's local runtime.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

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

pub fn maybe_crash(name: &'static str) -> Result<()> {
    let now = CRASH.with_borrow_mut(|c| match c {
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
    if now {
        CRASHED.with_borrow_mut(|l| l.push(name));
        return Err(Error::internal(format!("test crash at `{name}`")));
    }
    Ok(())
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
    for fields in [json!({}), json!({ "id": { "type": "text" } }), json!({ "a b": { "type": "text" } }),
        json!({ "a": { "type": "text", "boost": 0 } }), json!({ "a": { "type": "text", "language": "klingon" } }),
        json!({ "a": { "type": "text", "sortable": true } })] {
        call(&rt, RawRequest::put("/indexes/other").json(&json!({ "fields": fields })), 400).await;
    }
    call(&rt, RawRequest::get("/indexes/other"), 404).await;

    let docs = "/indexes/notes/documents";
    for doc in [json!({ "id": "" }), json!({ "title": "no id" }), json!({ "id": "a", "color": "red" }),
        json!({ "id": "a", "title": 3 }), json!({ "id": "a", "created": "yesterday" }), json!({ "id": "a", "owner": [1] })] {
        call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "fine" }, doc] })), 400).await;
    }
    call(&rt, RawRequest::post(docs).json(&json!({ "put": [] })), 400).await;
    // not supported yet, so it must not be ignored
    call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "a" }], "delete": ["b"] })), 400).await;
    call(&rt, RawRequest::post(docs).json(&json!({ "put": [{ "id": "a", "body": "x".repeat(1_000_001) }] })), 413).await;
    assert_eq!(info(&rt).await.accepted, 0);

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
        many.drain().await.unwrap(); // one segment per batch
        everything.extend(docs);
    }
    add(&one, &everything).await;
    one.drain().await.unwrap();
    assert_eq!((info(&many).await.segments, info(&one).await.segments), (12, 1));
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

/// Stops the work after every step in turn. Nothing may be lost, doubled or left behind.
#[tokio::test]
async fn a_crash_after_any_step_loses_nothing() {
    let mut steps = BTreeSet::new();
    for n in 0.. {
        assert!(n < 200, "the steps don't end");
        let rt = runtime();
        create(&rt).await;
        CRASHED.take();
        CRASH.set(Some(Crash::After(n)));
        let mut expected = vec![];
        for b in 0..3 {
            let docs = [json!({ "id": format!("a{b}"), "body": "kestrel" }), json!({ "id": format!("b{b}"), "body": "kestrel" })];
            let res = rt.call(RawRequest::post("/indexes/notes/documents").json(&json!({ "put": docs }))).await;
            // what was not accepted must not appear
            if res.status.as_u16() == 202 {
                expected.extend([format!("a{b}"), format!("b{b}")]);
            }
            if b == 1 {
                rt.drain().await.unwrap();
            }
        }
        settle(&rt).await;
        let crashed = CRASHED.take();
        let Some(at) = crashed.first() else {
            assert!(CRASH.take().is_some());
            break;
        };
        steps.insert(*at);

        let mut found = ids(&rt, "kestrel").await;
        found.sort();
        expected.sort();
        assert_eq!(found, expected, "after a crash at step {n}, `{at}`");
        let i = info(&rt).await;
        assert_eq!((i.applied, i.set_aside.len(), rt.dead_letters().unwrap().len()), (i.accepted, 0, 0), "{at}");
        let ctx = rt.ctx();
        let rows = ctx.table::<Record>().query(Record::partition(&"notes".to_string())).sort_key(SortKey::begins_with(BATCH_PREFIX)).await.unwrap();
        assert!(rows.items.is_empty(), "{at}");
        let files = ctx.bucket::<Files>().list("notes/batches/", None).await.unwrap().items.len();
        assert_eq!(files, (*at == "accept: file written") as usize, "{at}");
    }
    let all = ["accept: file written", "clean up: file deleted", "index: manifest replaced", "index: segment built",
        "index: segment uploaded", "index: started", "index: try noted"];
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

#[tokio::test]
async fn indexers_at_the_same_time_do_not_double() {
    let rt = LocalRuntime::builder(crate::app()).chaos(true).build().unwrap();
    create(&rt).await;
    let msg = || IndexBatches { index: "notes".into() };
    let handle = |ctx: Ctx| async move { crate::indexing::run(&ctx, msg()).await };
    for b in 0..6 {
        let docs: Vec<_> = (0..5).map(|i| json!({ "id": format!("d{b}{i}"), "body": "kestrel" })).collect();
        let (_, x, y, z) = futures::join!(add(&rt, &docs), handle(rt.ctx().clone()), handle(rt.ctx().clone()), handle(rt.ctx().clone()));
        x.and(y).and(z).unwrap();
    }
    let (x, y) = futures::join!(handle(rt.ctx().clone()), handle(rt.ctx().clone()));
    x.and(y).unwrap();
    let found = ids(&rt, "kestrel").await;
    assert_eq!((found.len(), found.iter().collect::<BTreeSet<_>>().len()), (30, 30));
    assert_eq!(info(&rt).await.documents, 30);
}
