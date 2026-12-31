#!/bin/sh
# Builds the browser version into ../../dist/ : cargo release wasm + wasm-bindgen glue + PWA shell.
# Needs: rustup target wasm32-unknown-unknown, wasm-bindgen-cli matching Cargo.lock's wasm-bindgen.
# Optional: wasm-opt (binaryen) for an extra size pass.
#
# Size profile (30 Dec 2026 optimisation): bimcraft-core and bimcraft-ui-egui used to
# compile at opt-level 0 to fit small build machines, which produced a 417 MB wasm
# (~55 MB gzip). They now compile at opt-level "s" with symbols stripped, on GitHub
# Actions (16 GB, JOBS=1). Override with BIMCRAFT_OPT=0|1|2|3|s|z if a smaller
# machine must build this. Dependencies keep opt-level 3 either way.
set -eu
cd "$(dirname "$0")/../.."
export PATH="$HOME/.cargo/bin:$PATH"
OPT="${BIMCRAFT_OPT:-s}"
JOBS="${JOBS:-1}"
echo "bimcraft-web build: opt-level=$OPT jobs=$JOBS"
cargo build -p bimcraft-web --target wasm32-unknown-unknown --release -j "$JOBS" \
  --config "profile.release.package.bimcraft-core.opt-level='$OPT'" \
  --config 'profile.release.package.bimcraft-core.codegen-units=2' \
  --config "profile.release.package.bimcraft-ui-egui.opt-level='$OPT'" \
  --config 'profile.release.package.bimcraft-ui-egui.codegen-units=2' \
  --config 'profile.release.strip=true' \
  --config 'profile.release.debug=0'
rm -rf dist
mkdir -p dist
wasm-bindgen --target web --no-typescript --out-dir dist --out-name bimcraft_web \
  target/wasm32-unknown-unknown/release/bimcraft_web.wasm
if command -v wasm-opt >/dev/null 2>&1; then
  echo "wasm-opt -Os pass"
  wasm-opt -Os --all-features dist/bimcraft_web_bg.wasm -o dist/bimcraft_web_bg.opt.wasm
  mv dist/bimcraft_web_bg.opt.wasm dist/bimcraft_web_bg.wasm
else
  echo "wasm-opt not found, skipping size pass"
fi
cp apps/bimcraft-web/index.html dist/index.html
cp apps/bimcraft-web/manifest.webmanifest dist/manifest.webmanifest
cp apps/bimcraft-web/icon-192.png dist/icon-192.png
cp apps/bimcraft-web/icon-512.png dist/icon-512.png
# Licences with the distributed app, as upstream's packages do (packaging/env.sh
# copy_docs): MIT/Apache + NOTICE, the embedded fonts' OFL texts, and the
# Apache-2.0-only rvt reader's own LICENSE/NOTICE.
cp LICENSE-MIT LICENSE-APACHE NOTICE dist/
mkdir -p dist/fonts/ibm-plex-sans dist/fonts/ibm-plex-mono dist/fonts/inter dist/crates/rvt
cp assets/fonts/ibm-plex-sans/OFL.txt dist/fonts/ibm-plex-sans/
cp assets/fonts/ibm-plex-mono/OFL.txt dist/fonts/ibm-plex-mono/
cp assets/fonts/inter/OFL.txt dist/fonts/inter/
cp crates/rvt/LICENSE crates/rvt/NOTICE dist/crates/rvt/
# Stamp the service worker with this build's version so each deploy gets a fresh
# cache and the previous version's cache is dropped on activation.
VERSION="${GITHUB_SHA:-$(date +%Y%m%d%H%M%S)}"
sed "s/__VERSION__/$VERSION/" apps/bimcraft-web/sw.js > dist/sw.js
ls -l dist
echo "wasm gzip -9 bytes:"
gzip -9 -c dist/bimcraft_web_bg.wasm | wc -c
