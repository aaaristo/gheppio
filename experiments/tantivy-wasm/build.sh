#!/bin/sh
# Builds pkg/: the WebAssembly module and its JavaScript glue. Needs wasm-bindgen-cli 0.2.131 in
# tools/ (cargo install wasm-bindgen-cli --version 0.2.131 --locked --root tools) and wasm-opt.
set -e
cd "$(dirname "$0")"
cargo build --release --target wasm32-unknown-unknown
f=$(ls -t target/wasm32-unknown-unknown/release/*.wasm target/wasm32-unknown-unknown/release/deps/*.wasm 2>/dev/null | head -1)
tools/bin/wasm-bindgen "$f" --target web --out-dir pkg --out-name engine
wasm-opt -Os --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals --enable-reference-types --enable-multivalue pkg/engine_bg.wasm -o pkg/engine_bg.wasm
ls -l pkg/engine_bg.wasm | awk '{print "wasm bytes", $5}'
echo "gzipped $(gzip -9c pkg/engine_bg.wasm | wc -c)"
