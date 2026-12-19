#!/usr/bin/env bash
# Link on Jammy on either native runner. The runner's Rust toolchain is portable,
# but its linker and libc may introduce newer mandatory symbol versions.
set -euo pipefail
target=$(rustc -vV | sed -n 's/^host: //p')
test "$target" = "${1:?expected native Linux target}"
docker run --rm --cpus=2 -v "$(rustc --print sysroot):/rust:ro" -v "$PWD:/src" -w /src \
  -e TARGET="$target" ubuntu:22.04 bash -euo pipefail -c '
    apt-get update -qq
    apt-get install -y --no-install-recommends gcc libc6-dev ca-certificates >/dev/null
    export PATH=/rust/bin:$PATH
    cargo build --release --locked --target "$TARGET" --bin computah
    binary=target/$TARGET/release/computah
    newest=$(objdump -T "$binary" | grep -oE "GLIBC_[0-9.]+" | sort -Vu | tail -1)
    echo "$TARGET requires $newest"
    printf "%s\n" "$newest" GLIBC_2.35 | sort -Vc
    "$binary" --self-test > /tmp/result || cat /tmp/result
    grep -q "\"protocol_version\"" /tmp/result
  '
