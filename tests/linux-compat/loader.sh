#!/usr/bin/env bash
set -euo pipefail
echo "Testing $2 in $1"
docker run --rm -v "$2:/computah:ro" "$1" bash -ceu '
  getconf GNU_LIBC_VERSION
  result=$(/computah --self-test) || echo "self-test exit $?"
  echo "$result"
  grep -q "\"protocol_version\"" <<< "$result"
'
