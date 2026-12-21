#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked
cargo build --release --locked --target x86_64-unknown-linux-musl
for kind in xsuaa ias; do
  dir="target/lab-$kind"
  mkdir -p "$dir"
  cp target/x86_64-unknown-linux-musl/release/rs-approuter "$dir/"
  cp "e2e/cf/$kind-app.json" "$dir/xs-app.json"
done
