use std::time::Instant;
use tantivy_wasm_experiment::{build, merge, pack::*, search::*};

/// Searches packs through the block cache, counting what a real bucket would see.
fn cold(packs: &[Vec<u8>], q: &str, label: bool) -> Vec<Hit> {
    let dirs: Vec<_> = packs.iter().map(|p| {
        let f = p.len() - footer_len(p);
        PackDirectory::from_footer(p.len(), &p[f..]).unwrap()
    }).collect();
    let mut s = Search::new(q, 10, dirs);
    let (mut rounds, mut requests, mut bytes) = (0, 0, 0);
    let t = Instant::now();
    loop {
        if let Some(hits) = s.run().unwrap() {
            if label {
                println!("{q:<24} rounds {rounds} requests {requests:>4} KB {:>6} compute {:?}", bytes / 1024, t.elapsed());
            }
            return hits;
        }
        let m = s.take_missing();
        assert!(!m.is_empty(), "stuck");
        rounds += 1;
        assert!(rounds < 50);
        for (i, r) in m { requests += 1; bytes += r.len(); s.supply(i, r.start, &packs[i][r]); }
    }
}

#[test]
fn block_cache_equals_plain_tantivy() {
    let (segments, docs) = (32u32, 2_000u32);
    let packs: Vec<Vec<u8>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..4).map(|w| sc.spawn(move || {
            (0..segments).filter(|i| i % 4 == w).map(|i| {
                let (ix, ram) = build(i * docs, (i + 1) * docs).unwrap();
                (i, pack(&ix, &ram).unwrap().iter().flat_map(|p| p.to_vec()).collect())
            }).collect::<Vec<_>>()
        })).collect();
        let mut v: Vec<_> = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
        v.sort_by_key(|x| x.0);
        v.into_iter().map(|x| x.1).collect()
    });
    let (_, ram) = build(0, segments * docs).unwrap();
    let whole = open(&ram).unwrap();
    println!("{segments} segments, pack {} KB, footer {} KB", packs[0].len() / 1024, footer_len(&packs[0]) / 1024);
    let (_, mram) = merge(packs.clone()).unwrap();
    let merged = open(&mram).unwrap();

    use tantivy_wasm_experiment::corpus::word;
    let (a, b, rare) = (word(3), word(400), word(20_000));
    let phrase = format!("\"{} {}\"", word(1), word(2));
    let queries = [b.clone(), rare.clone(), format!("{a} {b} {rare}"), phrase.clone(), format!("+{a} -{b}"),
        format!("title:{b}"), format!("{a} {b}@owner3"), "zuv*".to_string(), "zzzz".to_string()];
    let mut nonempty = 0;
    for q in &queries {
        let want = plain(&whole, q, 10).unwrap();
        let got = cold(&packs, q, true);
        nonempty += !want.is_empty() as u32;
        let scores = |h: &[Hit]| h.iter().map(|x| x.0.to_bits()).collect::<Vec<_>>();
        assert_eq!(scores(&want), scores(&got), "{q}");
        assert_eq!(scores(&want), scores(&plain(&merged, q, 10).unwrap()), "merged: {q}");
        // ids can only differ among hits tied with the last one, where either choice is right
        let last = want.last().map(|x| x.0);
        for (w, g) in want.iter().zip(&got) { if Some(w.0) != last { assert_eq!(w, g, "{q}"); } }
    }
    assert_eq!(nonempty, queries.len() as u32 - 1, "only the unknown word finds nothing");
}
