#!/usr/bin/env bash
# Runs ON a fresh Revyl Mac (arm64) with the candidate tree in ./src. Builds both macOS release archives the way
# .github/workflows/release.yml does and smoke-tests each binary (x64 under Rosetta). Output: ./out/*.tar.gz
set -euo pipefail
command -v rustup >/dev/null || [ -x ~/.cargo/bin/rustup ] ||
  curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal >/dev/null
. ~/.cargo/env
rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
cd src && out=../out && mkdir -p $out
for t in aarch64-apple-darwin x86_64-apple-darwin; do cargo build --release --locked -q --target $t --bin computah; done
{ COMPUTAH_SHARED_DAEMON=0 target/aarch64-apple-darwin/release/computah --self-test || true; } | grep -q '"protocol_version"'
file target/x86_64-apple-darwin/release/computah | grep -q x86_64
{ COMPUTAH_SHARED_DAEMON=0 arch -x86_64 target/x86_64-apple-darwin/release/computah --self-test || true; } | grep -q '"protocol_version"'
tar -czf $out/computah-darwin-arm64.tar.gz -C target/aarch64-apple-darwin/release computah
tar -czf $out/computah-darwin-x64.tar.gz -C target/x86_64-apple-darwin/release computah
ls -l $out
