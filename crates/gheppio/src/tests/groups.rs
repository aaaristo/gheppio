//! Large indexes, searched in groups (DESIGN.md, section 17).

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;

use rondine_local::{Fate, LocalBuilder, PieceStart};

use super::*;
use crate::engine::SearchRequest;
use crate::groups::{balance, split, FAN_OUT, GROUP_MB};
use crate::searching::search;

fn builder(group_mb: &str) -> LocalBuilder {
    LocalRuntime::builder(crate::app())
        .manual_clock(Timestamp::from_millis(1_800_000_000_000))
        .fetch_handler(|_| async { Err(Error::unavailable("no network in tests")) })
        .var(GROUP_MB, group_mb)
}

/// Fills an index whose segments are never merged, with changed and deleted documents and many equal texts.
async fn fill(rt: &LocalRuntime, r: &mut Random, batches: usize) {
    CRASH.set(Some(Crash::At("merge: segment built")));
    for _ in 0..batches {
        let mut put = BTreeMap::new();
        for _ in 0..14 {
            let (t, b) = (r.below(4), 1 + r.below(8));
            let id = format!("d{:03}", r.below(160));
            put.insert(id.clone(), json!({ "id": id, "title": r.words(t).join(" "), "body": r.words(b).join(" "), "owner": format!("o{}", r.below(3)) }));
        }
        let delete: Vec<String> = (0..2).map(|_| format!("d{:03}", r.below(160))).filter(|d| !put.contains_key(d)).collect();
        change(rt, &put.into_values().collect::<Vec<_>>(), &delete.iter().map(String::as_str).collect::<Vec<_>>()).await;
        index(rt).await;
    }
    settle(rt).await;
    CRASH.set(None);
    assert!(current(rt).await.segments.len() >= batches - 1);
}

/// Puts the segments into this many groups at random.
fn shuffle(m: &Manifest, r: &mut Random, groups: usize) -> Manifest {
    let mut m = m.clone();
    m.segments.iter_mut().for_each(|s| s.group = r.below(groups) as u16);
    m
}

fn random_query(r: &mut Random) -> String {
    let clause = |r: &mut Random| {
        let word = r.words(1).remove(0);
        let text = match r.below(6) {
            0 => format!("\"{}\"", r.words(2).join(" ")),
            1 => format!("{}*", &word[..1 + r.below(word.len() - 1)]),
            2 => format!("title:{word}"),
            _ => word,
        };
        if r.below(6) == 0 { format!("-{text}") } else { text }
    };
    (0..r.below(5)).map(|_| clause(r)).collect::<Vec<_>>().join(" ")
}

#[tokio::test]
async fn groups_find_exactly_what_one_run_finds() {
    let pieces = Arc::new(AtomicUsize::new(0));
    let count = pieces.clone();
    let rt = builder("300")
        .on_piece(move |_| {
            count.fetch_add(1, SeqCst);
            Fate::Run
        })
        .build()
        .unwrap();
    create_with_meaning(&rt).await;
    let mut r = Random(23);
    fill(&rt, &mut r, 14).await;
    let (index, m) = (notes(&rt).await, current(&rt).await);
    assert_eq!((info(&rt).await.meaning.unwrap().waiting, split(&m).len()), (0, 1));

    let (mut hits, mut refused) = (0, 0);
    for n in 0..450 {
        let (by, limit) = (["words", "meaning", "both"][n % 3], [1, 7, 100][r.below(3)]);
        let request = json!({
            "query": random_query(&mut r),
            "match": by,
            "limit": limit,
            "filter": if r.below(3) == 0 { json!({ "owner": format!("o{}", r.below(3)) }) } else { json!({}) },
        });
        let parsed: SearchRequest = serde_json::from_value(request.clone()).unwrap();
        let expected = search(rt.ctx(), &index, &m, &parsed).await;
        assert_eq!(pieces.load(SeqCst), 0, "one group needs no pieces");
        let in_groups = shuffle(&m, &mut r, 2 + n % 7);
        let found = search(rt.ctx(), &index, &in_groups, &parsed).await;
        assert!(pieces.swap(0, SeqCst) > 0 || expected.is_err(), "{request}");
        assert_eq!(found, expected, "{request}");
        if let Ok(l) = &expected {
            // a longer list only adds to a shorter one
            let all = search(rt.ctx(), &index, &in_groups, &SearchRequest { limit: Some(100), ..parsed }).await.unwrap();
            assert_eq!(all[..l.len()], l[..], "{request}");
            pieces.store(0, SeqCst);
        }
        match expected {
            Ok(l) => hits += l.len(),
            Err(_) => refused += 1,
        }
    }
    assert!(hits > 5_000 && refused < 150, "the test does too little: {hits} hits, {refused} refused");
}

#[tokio::test]
async fn a_prefix_is_limited_in_all_groups_together() {
    let rt = builder("300").build().unwrap();
    create_with_meaning(&rt).await;
    for half in 0..2 {
        let words = |d: usize| (0..60).map(|w| format!("many{half}x{d}x{w}")).collect::<Vec<_>>().join(" ");
        add(&rt, &(0..10).map(|d| json!({ "id": format!("d{half}{d}"), "body": words(d) })).collect::<Vec<_>>()).await;
        index(&rt).await;
    }
    rt.drain().await.unwrap();
    let (index, mut m) = (notes(&rt).await, current(&rt).await);
    assert_eq!(m.segments.len(), 2);
    for groups in [1, 2] {
        m.segments[1].group = groups - 1;
        for request in [json!({ "query": "many*" }), json!({ "query": "hover -many*", "match": "meaning" })] {
            let e = search(rt.ctx(), &index, &m, &serde_json::from_value(request).unwrap()).await.unwrap_err();
            assert!(e.kind() == rondine::ErrorKind::LimitExceeded && e.message().contains("many*"), "{groups}: {e}");
        }
        let found = search(rt.ctx(), &index, &m, &serde_json::from_value(json!({ "query": "many1*" })).unwrap()).await.unwrap();
        assert_eq!(found.len(), 10);
    }
}

#[tokio::test]
async fn long_stored_fields_are_read_later() {
    let rt = builder("300").build().unwrap();
    create(&rt).await;
    // 1 MB of stored titles in each segment, but a group may only send 256 KB of them
    for s in 0..3 {
        let title = |d: usize| format!("kestrel {}", format!("w{s}{d} ").repeat(25_000));
        add(&rt, &(0..10).map(|d| json!({ "id": format!("d{s}{d}"), "title": title(d), "owner": "ada" })).collect::<Vec<_>>()).await;
        index(&rt).await;
    }
    let (index, m) = (notes(&rt).await, current(&rt).await);
    let request: SearchRequest = serde_json::from_value(json!({ "query": "kestrel", "limit": 30 })).unwrap();
    let expected = search(rt.ctx(), &index, &m, &request).await.unwrap();
    assert!(expected.len() == 30 && expected.iter().all(|h| h.fields["title"].as_str().unwrap().len() > 100_000));
    let mut in_groups = m.clone();
    in_groups.segments.iter_mut().zip([0, 1, 1]).for_each(|(s, g)| s.group = g);
    assert_eq!(search(rt.ctx(), &index, &in_groups, &request).await.unwrap(), expected);
}

/// An index of several groups, made by the app itself. `fate` decides about each piece, by its name and how
/// many of that name started before.
async fn grouped(at_once: usize, fan_out: &str, fate: impl Fn(&PieceStart, usize) -> Fate + Send + Sync + 'static) -> LocalRuntime {
    let started = [AtomicUsize::new(0), AtomicUsize::new(0)];
    let on_piece = move |p: &PieceStart| {
        let n = started[(p.name == "search_group") as usize].fetch_add(1, SeqCst);
        fate(p, n)
    };
    let rt = builder("0.012").var(FAN_OUT, fan_out).pieces_at_once(at_once).on_piece(on_piece).build().unwrap();
    create_with_meaning(&rt).await;
    fill(&rt, &mut Random(5), 8).await;
    let groups = split(&current(&rt).await).len();
    assert!((3..=9).contains(&groups), "{groups} groups");
    rt
}

fn request(by: &str) -> RawRequest {
    RawRequest::post("/indexes/notes/search").json(&json!({ "query": "kestrel hov*", "match": by }))
}

#[tokio::test]
async fn a_group_that_fails_is_asked_once_more() {
    let expected = {
        let rt = grouped(100, "32", |_, _| Fate::Run).await;
        call(&rt, request("both"), 200).await.body_text()
    };
    for piece in ["count_group", "search_group"] {
        for error in [Error::unavailable("broken"), Error::internal("broken")] {
            let e = error.clone();
            let once = grouped(100, "32", move |p, n| if p.name == piece && n == 1 { Fate::Fail(e.clone()) } else { Fate::Run }).await;
            assert_eq!(call(&once, request("both"), 200).await.body_text(), expected);
            let always = grouped(100, "32", move |p, _| {
                let is_first = p.input["segments"]["segments"][0]["group"].is_null();
                if p.name == piece && is_first { Fate::Fail(error.clone()) } else { Fate::Run }
            });
            let res = call(&always.await, request("both"), 503).await;
            assert!(res.body_text().contains("part of the index"), "{}", res.body_text());
        }
    }
    // a cloud that is busy, or runs only two at once
    let refusing = grouped(100, "32", |_, n| if n < 3 { Fate::Refuse } else { Fate::Run }).await;
    assert_eq!(call(&refusing, request("both"), 200).await.body_text(), expected);
    let small = grouped(2, "32", |_, _| Fate::Run).await;
    assert_eq!(call(&small, request("both"), 200).await.body_text(), expected);
    let in_turn = grouped(1, "1", |_, _| Fate::Run).await;
    assert_eq!(call(&in_turn, request("both"), 200).await.body_text(), expected);
}

#[tokio::test]
async fn changes_between_the_two_rounds_do_not_show() {
    let rt = grouped(100, "32", |_, _| Fate::Run).await;
    let expected = call(&rt, request("both"), 200).await.body_text();
    let before = current(&rt).await;
    let (ctx, index) = (rt.ctx().clone(), notes(&rt).await);
    let wanted: SearchRequest = serde_json::from_value(json!({ "query": "kestrel hov*", "match": "both" })).unwrap();
    let changing = async {
        change(&rt, &[json!({ "id": "new", "title": "kestrel hover" })], &["d001", "d002", "d003"]).await;
        settle(&rt).await; // with merges
    };
    let found = interrupt(async { search(&ctx, &index, &before, &wanted).await }, "search: counted", changing).await.unwrap();
    assert_eq!(found, serde_json::from_str::<SearchResponse>(&expected).unwrap().hits);
    let after = current(&rt).await;
    assert!(after.segments.len() < before.segments.len(), "nothing was merged");
    assert_ne!(call(&rt, request("both"), 200).await.body_text(), expected);

    fill(&rt, &mut Random(6), 8).await; // several groups again
    let after = current(&rt).await;
    let deleting = async {
        assert!(delete_index(&rt, "c1").await);
        rt.drain().await.unwrap();
        assert!(stored(&rt).await.is_empty());
    };
    let e = interrupt(async { search(&ctx, &index, &after, &wanted).await }, "search: counted", deleting).await.unwrap_err();
    assert_eq!(e.kind(), rondine::ErrorKind::NotFound);
}

#[tokio::test]
async fn an_index_deleted_between_the_rounds_is_not_found() {
    let rt = grouped(100, "32", |_, _| Fate::Run).await;
    let deleting = async {
        assert!(delete_index(&rt, "c1").await);
        rt.drain().await.unwrap();
    };
    let res = interrupt(rt.call(request("words")), "search: counted", deleting).await;
    assert_eq!(res.status.as_u16(), 404, "{}", res.body_text());
}

#[tokio::test]
async fn wrong_settings_are_named() {
    for (name, values) in [(GROUP_MB, ["0", "-1", "NaN", "inf", "big"]), (FAN_OUT, ["0", "33", "-1", "1.5", ""])] {
        for value in values {
            let rt = builder("300").var(name, value).build().unwrap();
            let e = crate::groups::target(rt.ctx()).err().or(crate::groups::fan_out(rt.ctx()).err());
            assert!(e.is_some_and(|e| e.message().contains(name)), "{name}={value}");
        }
    }
    let rt = runtime();
    assert_eq!((crate::groups::target(rt.ctx()).unwrap(), crate::groups::fan_out(rt.ctx()).unwrap()), (300.0 * 1024.0 * 1024.0, 32));
}

/// Whoever deploys Gheppio from another project gets these without setting anything.
#[test]
fn groups_are_smaller_on_cloudflare() {
    use rondine::app::Cloud;
    let m = crate::app().manifest();
    let default = |name, cloud| m.vars.iter().find(|v| v.name == name).unwrap().default_on(Some(cloud));
    for cloud in Cloud::ALL {
        let mb = if cloud == Cloud::Cloudflare { "32" } else { "300" };
        assert_eq!((default(GROUP_MB, cloud), default(FAN_OUT, cloud)), (Some(mb), Some("32")), "{}", cloud.name());
    }
}

/// Segments come, are merged and go, first until the index is large and then until it is empty.
#[test]
fn groups_stay_balanced_and_few_segments_move() {
    const TARGET: f64 = 100.0;
    for vectors in [false, true] {
        let mut r = Random(3);
        let mut segments: Vec<SegmentEntry> = vec![];
        let mut n = 0;
        let mut new = |load: u64, group| {
            n += 1;
            let part = |count| VectorPart { file: Ulid::from_parts(1, n), at: 0, count, cut: 0, failed: 0 };
            let (size, vectors) = if vectors { (1, vec![part(load as u32 * 500)]) } else { (load, vec![]) };
            SegmentEntry { id: Ulid::from_parts(0, n), size, footer: 0, documents: 1, deletes: None, texts: None, vectors, group }
        };
        let load = |s: &SegmentEntry| s.size.max(s.vectors.iter().map(|v| v.count as u64 / 500).sum()) as f64;
        let (mut most, mut moved, mut changes) = (0, 0, 0);
        for step in 0..3_000 {
            let before = segments.clone();
            let grows = step < 1_500;
            if grows || segments.is_empty() {
                // a wrong number, which must not matter
                segments.push(new(1 + r.below(8) as u64, 7));
            }
            if segments.len() > 4 && r.below(4) == 0 {
                let taken: Vec<_> = (0..4).map(|_| segments.swap_remove(r.below(segments.len()))).collect();
                segments.push(new((taken.iter().map(load).sum::<f64>() as u64).min(20), 0));
            }
            if !grows && !segments.is_empty() {
                segments.swap_remove(r.below(segments.len()));
            }
            let count = |l: &[SegmentEntry]| l.iter().map(|s| s.group).collect::<BTreeSet<_>>().len();
            let known: BTreeSet<Ulid> = before.iter().map(|s| s.id).collect();
            balance(&mut segments, &known, TARGET);

            let mut loads: BTreeMap<u16, f64> = BTreeMap::new();
            segments.iter().for_each(|s| *loads.entry(s.group).or_default() += load(s));
            let total: f64 = loads.values().sum();
            assert!(loads.len() as f64 >= (total / TARGET).ceil(), "step {step}: {loads:?}");
            assert!(loads.len() as f64 <= (total / TARGET / 0.75).ceil() + 1.0, "step {step}: {loads:?}");
            let largest = loads.values().fold(0.0f64, |a, b| a.max(*b));
            assert!(largest <= 1.6 * TARGET, "step {step}: {loads:?}");
            if count(&segments) == count(&before) {
                let stay = segments.iter().filter(|s| before.iter().any(|b| b.id == s.id && b.group == s.group)).count();
                let old = segments.iter().filter(|s| known.contains(&s.id)).count();
                moved += old - stay;
                changes += 1;
            }
            most = most.max(loads.len());
        }
        assert!(most >= 10, "only {most} groups");
        assert!(moved < changes / 2, "{moved} segments moved in {changes} changes");
        let known = segments.iter().map(|s| s.id).collect();
        let before = segments.clone();
        balance(&mut segments, &known, TARGET);
        balance(&mut segments, &known, TARGET);
        let twice = segments.clone();
        balance(&mut segments, &known, TARGET);
        assert_eq!(segments, twice, "it doesn't settle: {before:?}");
    }
}

#[test]
fn new_segments_go_to_the_smallest_group() {
    let entry = |n, size, group| SegmentEntry { id: Ulid::from_parts(0, n), size, footer: 0, documents: 1, deletes: None, texts: None, vectors: vec![], group };
    let mut segments = vec![entry(1, 50, 0), entry(2, 20, 1), entry(3, 10, 0)];
    let known = [segments[0].id, segments[1].id].into();
    balance(&mut segments, &known, 100.0);
    assert_eq!(segments.iter().map(|s| s.group).collect::<Vec<_>>(), [0, 1, 1]);
}

/// An index from before there were groups, or with another setting, gets them step by step.
#[test]
fn one_large_group_is_divided() {
    let entry = |n| SegmentEntry { id: Ulid::from_parts(0, n), size: 16, footer: 0, documents: 1, deletes: None, texts: None, vectors: vec![], group: 0 };
    let mut segments: Vec<_> = (0..60).map(entry).collect();
    let known = segments.iter().map(|s| s.id).collect();
    let largest = |l: &[SegmentEntry]| (0..20).map(|g| l.iter().filter(|s| s.group == g).count() * 16).max().unwrap();
    for _ in 0..30 {
        balance(&mut segments, &known, 100.0);
    }
    assert!(largest(&segments) <= 128, "{}", largest(&segments));
    let old: Value = serde_json::to_value(entry(1)).unwrap();
    assert!(old.get("group").is_none(), "an index with one group looks as before");
}
