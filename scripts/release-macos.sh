#!/bin/sh
# Build the macOS release assets for a tag, on a Mac:  sh scripts/release-macos.sh vX.Y.Z
# Output: dist-macos/hx-macos-aarch64 (+ optional dist-macos/hx-macos-x86_64), each with a
# .sha256. Upload both to the matching GitHub release so `hx update` works on macOS:
#   gh release upload vX.Y.Z dist-macos/hx-macos-aarch64 dist-macos/hx-macos-x86_64
#
# Linux assets (binary, tarball, .deb, apt) come from scripts/release.sh on the homeserver;
# macOS cannot be cross-built there, hence this separate step.
set -eu
tag="${1:?usage: release-macos.sh vX.Y.Z}"
cd "$(dirname "$0")/.."

rm -rf dist-macos && mkdir -p dist-macos
target_dir="${CARGO_TARGET_DIR:-target}"

# Native build on this Mac is the aarch64 binary.
cargo build --release --locked
cp "$target_dir/release/hx" dist-macos/hx-macos-aarch64
( cd dist-macos && shasum -a 256 hx-macos-aarch64 > hx-macos-aarch64.sha256 )

# Cross-build for Intel Macs when the x86_64 target is installed.
if rustup target list --installed 2>/dev/null | grep -q '^x86_64-apple-darwin$'; then
  cargo build --release --locked --target x86_64-apple-darwin
  cp "$target_dir/x86_64-apple-darwin/release/hx" dist-macos/hx-macos-x86_64
  ( cd dist-macos && shasum -a 256 hx-macos-x86_64 > hx-macos-x86_64.sha256 )
else
  echo "note: x86_64-apple-darwin target not installed; skipping hx-macos-x86_64 (install with: rustup target add x86_64-apple-darwin)"
fi

ls -1 dist-macos
cat dist-macos/hx-macos-*.sha256
