#!/bin/sh
# Build release artifacts for a tag: sh scripts/release.sh v0.6.0
# Output: dist/hx_<version>_linux_amd64.tar.gz, dist/hx-linux-x86_64 (+ .sha256),
# dist/checksums.txt, dist/*.deb and the apt repository in dist/apt (signed
# with the "hx apt" GPG key, or unsigned with HX_APT_UNSIGNED=1).
set -eu
tag="${1:?usage: release.sh vX.Y.Z}"
ver="${tag#v}"
cd "$(dirname "$0")/.."

# The assets are named linux/x86_64/amd64: refuse to build them anywhere else.
# (v0.7.0-v0.10.0 were once built on a Mac and shipped a Mach-O binary as
# hx-linux-x86_64, which broke `hx update` on Linux with "Exec format error".)
if [ "$(uname -s)" != Linux ] || [ "$(uname -m)" != x86_64 ]; then
  echo "release.sh must run on Linux x86_64 (this is $(uname -s) $(uname -m)); use release-macos.sh on a Mac" >&2
  exit 1
fi

rm -rf dist && mkdir -p dist

# Static (musl), so it runs on any x86-64 distro. Needs `musl-tools` and
# `rustup target add x86_64-unknown-linux-musl`.
cargo build --release --locked --target x86_64-unknown-linux-musl
bin=target/x86_64-unknown-linux-musl/release/hx

# Belt and braces: the binary itself must be an x86-64 ELF.
if ! od -An -c -N4 "$bin" | tr -d ' \n' | grep -q '177ELF'; then
  echo "$bin is not an ELF binary; refusing to package it as linux" >&2
  exit 1
fi

name="hx_${ver}_linux_amd64"
mkdir -p "dist/$name"
cp "$bin" "dist/$name/hx"
cp LICENSE README.md "dist/$name/"
tar -C dist -czf "dist/$name.tar.gz" "$name"
rm -rf "dist/$name"

cp "$bin" dist/hx-linux-x86_64
( cd dist && shasum -a 256 hx-linux-x86_64 > hx-linux-x86_64.sha256 )
( cd dist && shasum -a 256 *.tar.gz hx-linux-x86_64 > checksums.txt && cat checksums.txt )

python3 scripts/deb.py "$tag" --binary "$bin"
if [ "${HX_APT_UNSIGNED:-0}" = 1 ]; then
  python3 scripts/apt.py --unsigned
else
  python3 scripts/apt.py
fi
