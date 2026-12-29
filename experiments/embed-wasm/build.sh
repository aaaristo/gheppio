#!/bin/sh
# Builds pkg/with and pkg/without the model. Uses wasm-bindgen from ../tantivy-wasm/tools, and wasm-opt.
set -e
cd "$(dirname "$0")"
for v in with without; do
  [ $v = with ] && f="" || f="--no-default-features"
  cargo build --release --target wasm32-unknown-unknown $f
  ../tantivy-wasm/tools/bin/wasm-bindgen target/wasm32-unknown-unknown/release/embed_wasm_experiment.wasm --target web --out-dir pkg/$v --out-name engine
  wasm-opt -Os --enable-simd --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals --enable-reference-types --enable-multivalue pkg/$v/engine_bg.wasm -o pkg/$v/engine_bg.wasm
  echo "$v the model: $(wc -c < pkg/$v/engine_bg.wasm) bytes, gzipped $(gzip -9c pkg/$v/engine_bg.wasm | wc -c)"
done
