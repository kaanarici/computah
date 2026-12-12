#!/bin/sh
# Builds ComputahFixture, ComputahCover, ComputahSteal, ComputahSecure and ComputahGrab .app bundles (same binary,
# distinct bundle ids) into build/.
set -eu
cd "$(dirname "$0")"
mkdir -p build
swiftc -O -target "$(uname -m)-apple-macos13" -o build/fixture Fixture.swift
for name in ComputahFixture ComputahCover ComputahSteal ComputahSecure ComputahGrab; do
  app="build/$name.app/Contents"
  mkdir -p "$app/MacOS"
  cp build/fixture "$app/MacOS/$name"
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
