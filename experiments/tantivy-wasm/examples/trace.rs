//! Shows what each round of a cold search fetches from one segment.
use tantivy_wasm_experiment::{build, corpus::word, pack::*, search::*};
fn main() {
    let n = std::env::args().nth(1).unwrap().parse().unwrap();
    let (ix, ram) = build(0, n).unwrap();
    let p: Vec<u8> = pack(&ix, &ram).unwrap().iter().flat_map(|p| p.to_vec()).collect();
    let f = p.len() - footer_len(&p);
    let whole = PackDirectory::in_memory(p.clone()).unwrap();
    println!("{} KB, footer {} KB, files {:?}", p.len() / 1024, (p.len() - f) / 1024, whole.files_in(&(0..f)));
    for q in [word(20_000), format!("{} {} {}", word(3), word(400), word(20_000)), format!("\"{} {}\"", word(1), word(2))] {
        println!("{q}");
        let dir = PackDirectory::from_footer(p.len(), &p[f..]).unwrap();
        let mut s = Search::new(&q, 10, vec![dir]);
        let mut round = 0;
        while s.run().unwrap().is_none() {
            round += 1;
            for (i, r) in s.take_missing() {
                let names: Vec<_> = whole.files_in(&r).into_iter().map(|x| x.0).collect();
                println!("  round {round}: {} KB of {}", r.len() / 1024, names.join("+"));
                s.supply(i, r.start, &p[r]);
            }
        }
    }
}
