#!/usr/bin/env sh
# Build the browser-only version of the lab into docs/ (served by GitHub
# Pages). It's the same web app plus the Rust core compiled to WebAssembly;
# with no server to talk to, app.js runs the simulator in the browser.
set -eu
cd "$(dirname "$0")/.."
rustup target add wasm32-unknown-unknown >/dev/null 2>&1 || true
cargo build --release --target wasm32-unknown-unknown -p splitbrain-wasm
mkdir -p docs
cp web/index.html web/app.js web/style.css web/worker.js docs/
cp target/wasm32-unknown-unknown/release/splitbrain_wasm.wasm docs/splitbrain.wasm
touch docs/.nojekyll
echo "Built docs/ ($(du -sh docs | cut -f1)). Preview: python3 -m http.server -d docs 8000"
