//! Prints plain Tantivy's answers for documents 0..N, to compare with the Worker's.
use tantivy_wasm_experiment::{build, corpus::word, search::*};
fn main() {
    let n = std::env::args().nth(1).unwrap().parse().unwrap();
    let (_, ram) = build(0, n).unwrap();
    let s = open(&ram).unwrap();
    let (a, b, rare) = (word(3), word(400), word(20_000));
    let qs = [b.clone(), rare.clone(), format!("{a} {b} {rare}"), format!("\"{} {}\"", word(1), word(2)),
        format!("+{a} -{b}"), format!("title:{b}"), format!("{a} {b}@owner3"), "zuv*".into(), "zzzz".into()];
    let v: Vec<_> = qs.iter().map(|q| serde_json::json!({ "q": q, "hits": plain(&s, q, 10).unwrap() })).collect();
    println!("{}", serde_json::to_string(&v).unwrap());
}
