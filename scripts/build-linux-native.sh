#!/usr/bin/env bash
# Link on Jammy on either native runner. The runner's Rust toolchain is portable,
# but its linker and libc may introduce newer mandatory symbol versions.
set -euo pipefail
target=$(rustc -vV | sed -n 's/^host: //p')
test "$target" = "${1:?expected native Linux target}"
docker run --rm -v "$(rustc --print sysroot):/rust:ro" -v "$PWD:/src" -w /src \
  -e TARGET="$target" ubuntu:22.04 bash -ceu '
    apt-get update -qq
    apt-get install -y --no-install-recommends gcc libc6-dev ca-certificates >/dev/null
    export PATH=/rust/bin:$PATH
    cargo build --release --locked --target "$TARGET" --bin computah
    binary=target/$TARGET/release/computah
    readelf -WV "$binary" | grep "Name: GLIBC_"
    "$binary" --self-test > /tmp/result || cat /tmp/result
    grep -q "\"protocol_version\"" /tmp/result
  '
