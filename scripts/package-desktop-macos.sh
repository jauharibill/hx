#!/bin/sh
# Package hx-desktop as Helix.app, one zip per Mac architecture:
#   sh scripts/package-desktop-macos.sh
# Needs release builds of hx-desktop (native, plus x86_64-apple-darwin).
# Output: dist-macos/Helix-macos-{aarch64,x86_64}.zip (+ .sha256).
# The app is only ad-hoc signed (not notarized): Gatekeeper asks on first open.
set -eu
cd "$(dirname "$0")/.."
ver=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
out=dist-macos
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$out" "$work/icon.iconset"

# Icon from the logo (Quick Look renders the SVG).
qlmanage -t -s 1024 -o "$work" docs/logo.svg >/dev/null
for s in 16 32 128 256 512; do
  sips -z $s $s "$work/logo.svg.png" --out "$work/icon.iconset/icon_${s}x${s}.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) "$work/logo.svg.png" --out "$work/icon.iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$work/icon.iconset" -o "$work/Helix.icns"

for arch in aarch64 x86_64; do
  if [ $arch = aarch64 ]; then bin=target/release/hx-desktop; else bin=target/x86_64-apple-darwin/release/hx-desktop; fi
  app="$work/$arch/Helix.app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
  cp "$bin" "$app/Contents/MacOS/hx-desktop"
  cp "$work/Helix.icns" "$app/Contents/Resources/Helix.icns"
  cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Helix</string>
  <key>CFBundleDisplayName</key><string>Helix</string>
  <key>CFBundleIdentifier</key><string>id.web.bill.helix.desktop</string>
  <key>CFBundleExecutable</key><string>hx-desktop</string>
  <key>CFBundleIconFile</key><string>Helix</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$ver</string>
  <key>CFBundleVersion</key><string>$ver</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
  codesign --force -s - "$app"
  zip="$out/Helix-macos-$arch.zip"
  rm -f "$zip"
  ditto -c -k --keepParent "$app" "$zip"
  ( cd "$out" && shasum -a 256 "Helix-macos-$arch.zip" > "Helix-macos-$arch.zip.sha256" )
done
ls -lh "$out"/Helix-macos-*
