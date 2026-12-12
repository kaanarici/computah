#!/usr/bin/env bash
# Runs ON a fresh Boat Ubuntu 24.04 VM (x86_64) with the candidate tree in ./src. Builds the four non-macOS release
# archives the way .github/workflows/release.yml names them (one binary at the archive root) and `npm pack`s the MCP
# package. Windows targets cross-build with cargo-xwin (MSVC ABI, as releases are); linux-arm64 with the GNU cross gcc.
# Output: ./out/*.tar.gz, *.zip, computah-driver-*.tgz
set -euo pipefail
sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq gcc-aarch64-linux-gnu libc6-dev-arm64-cross lld llvm zip >/dev/null
rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-pc-windows-msvc aarch64-pc-windows-msvc >/dev/null
command -v cargo-xwin >/dev/null || cargo install --locked -q cargo-xwin
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
cd src
out=../out && mkdir -p $out
cargo build --release --locked -q --target x86_64-unknown-linux-gnu --bin computah
cargo build --release --locked -q --target aarch64-unknown-linux-gnu --bin computah
for t in x86_64 aarch64; do cargo xwin build --release --locked -q --target $t-pc-windows-msvc --bin computah; done
tar -czf $out/computah-linux-x64.tar.gz -C target/x86_64-unknown-linux-gnu/release computah
tar -czf $out/computah-linux-arm64.tar.gz -C target/aarch64-unknown-linux-gnu/release computah
zip -qj $out/computah-win32-x64.zip target/x86_64-pc-windows-msvc/release/computah.exe
zip -qj $out/computah-win32-arm64.zip target/aarch64-pc-windows-msvc/release/computah.exe
{ target/x86_64-unknown-linux-gnu/release/computah --self-test || true; } | grep -q '"protocol_version"'
(cd mcp && npm ci --silent --no-audit --no-fund && npm run build --silent && npm pack --silent --pack-destination ../$out >/dev/null)
ls -l $out
