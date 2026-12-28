//! Does ln() of this machine equal the one in WebAssembly, for every BM25 idf over N documents?
fn main() {
    let n = 64_000u64;
    let (mut differ, mut example) = (0, None);
    for df in 1..=n {
        let x = 1.0 + ((n - df) as f32 + 0.5) / (df as f32 + 0.5);
        let (a, b) = (x.ln(), libm::logf(x));
        if a != b { differ += 1; example.get_or_insert((df, a, b)); }
    }
    println!("{differ} of {n} idf values differ, e.g. {example:?}");
}
