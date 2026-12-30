#!/bin/sh
# Builds the browser spike into ../../dist/ : cargo release wasm + wasm-bindgen glue + index.html.
# Needs: rustup target wasm32-unknown-unknown, wasm-bindgen-cli matching Cargo.lock's wasm-bindgen.
set -eu
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"
# Needs a build machine with well over 6 GB of RAM: rustc codegen on bimcraft-core alone
# (578k lines) peaks around 5.7-5.9 GB RSS even at opt-level 0, and OOM-killed on a 6 GB VM
# in every configuration tried (see SPIKE.md). 12 GB+ recommended; drop the --config lines
# there for a fully optimised build. The dependencies keep opt-level 3 either way.
cargo build -p bimcraft-web --target wasm32-unknown-unknown --release -j "${JOBS:-1}" \
  --config 'profile.release.package.bimcraft-core.opt-level=0' \
  --config 'profile.release.package.bimcraft-core.codegen-units=2' \
  --config 'profile.release.package.bimcraft-ui-egui.opt-level=0' \
  --config 'profile.release.package.bimcraft-ui-egui.codegen-units=2'
rm -rf dist
mkdir -p dist
wasm-bindgen --target web --no-typescript --out-dir dist --out-name bimcraft_web \
  target/wasm32-unknown-unknown/release/bimcraft_web.wasm
cp apps/bimcraft-web/index.html dist/index.html
ls -l dist
gzip -9 -c dist/bimcraft_web_bg.wasm | wc -c
