#!/bin/sh
# Build release artifacts for a tag: sh scripts/release.sh v0.3.0
# Output: dist/hx_<version>_linux_amd64.tar.gz, dist/hx-linux-x86_64 (+ .sha256),
# dist/checksums.txt, dist/*.deb and the apt repository in dist/apt (signed
# with the "hx apt" GPG key, or unsigned with HX_APT_UNSIGNED=1).
set -eu
tag="${1:?usage: release.sh vX.Y.Z}"
ver="${tag#v}"
cd "$(dirname "$0")/.."
rm -rf dist && mkdir -p dist

cargo build --release --locked

name="hx_${ver}_linux_amd64"
mkdir -p "dist/$name"
cp target/release/hx "dist/$name/hx"
cp LICENSE README.md "dist/$name/"
tar -C dist -czf "dist/$name.tar.gz" "$name"
rm -rf "dist/$name"

cp target/release/hx dist/hx-linux-x86_64
( cd dist && shasum -a 256 hx-linux-x86_64 > hx-linux-x86_64.sha256 )
( cd dist && shasum -a 256 *.tar.gz hx-linux-x86_64 > checksums.txt && cat checksums.txt )

python3 scripts/deb.py "$tag"
if [ "${HX_APT_UNSIGNED:-0}" = 1 ]; then
  python3 scripts/apt.py --unsigned
else
  python3 scripts/apt.py
fi
