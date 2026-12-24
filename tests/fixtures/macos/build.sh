#!/bin/sh
# Builds ComputahFixture, ComputahCover, ComputahSteal, ComputahSecure and ComputahGrab .app bundles (same binary,
# distinct bundle ids) into build/.
set -eu
cd "$(dirname "$0")"
mkdir -p build
if [ "${1:-}" = canvas ]; then
  swiftc -j 4 -o build/canvas InputCanvas.swift
  set -- Canvas
  binary=build/canvas
else
  set -- ComputahFixture ComputahCover ComputahSteal ComputahSecure ComputahGrab
  swiftc -O -target "$(uname -m)-apple-macos13" -o build/fixture Fixture.swift
  binary=build/fixture
fi
for name do
  app="build/$name.app/Contents"
  mkdir -p "$app/MacOS"
  cp "$binary" "$app/MacOS/$name"
  cat >"$app/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.computah.$name</string>
<key>CFBundleName</key><string>$name</string>
<key>CFBundleExecutable</key><string>$name</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
EOF
done
