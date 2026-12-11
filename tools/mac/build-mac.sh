#!/usr/bin/env bash
# macOS build: a universal Anarchia.app (Apple Silicon + Intel) and Anarchia.dmg in dist/.
# Run on a Mac with Rust (rustup) and the Xcode command line tools: bash tools/mac/build-mac.sh
# (cargo xtask can't run here: the repo's .cargo/config.toml builds for Windows by default, so
# every cargo command below names its target.)
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT=$PWD
OUT=${OUT:-$ROOT/dist}
VERSION=$(grep -m1 '^version' apps/reaper-desktop/Cargo.toml | cut -d'"' -f2)
TARGETS=${TARGETS:-"aarch64-apple-darwin x86_64-apple-darwin"}

echo "== build ($TARGETS)"
BINS=()
for t in $TARGETS; do
  rustup target add "$t" >/dev/null
  MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release -p reaper-desktop --target "$t"
  BINS+=("target/$t/release/anarchia")
done

echo "== bundle"
APP="$OUT/Anarchia.app"
rm -rf "$APP"; mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create -output "$APP/Contents/MacOS/anarchia" "${BINS[@]}"
sed "s/VERSION/$VERSION/g" tools/mac/Info.plist > "$APP/Contents/Info.plist"
# Icon: the same PNG as the other platforms, at every size macOS wants.
ICONSET=$(mktemp -d)/Anarchia.iconset; mkdir -p "$ICONSET"
for s in 16 32 128 256 512; do
  sips -z $s $s apps/reaper-desktop/assets/icon.png --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  sips -z $((s*2)) $((s*2)) apps/reaper-desktop/assets/icon.png --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Anarchia.icns"
# Translation models, if `cargo xtask models` put them in dist/models.
[ -d "$OUT/models" ] && cp -R "$OUT/models" "$APP/Contents/Resources/models"
# Ad-hoc signature (no Apple developer account): needed to run on Apple Silicon at all.
codesign --force --deep --sign - "$APP"

echo "== dmg"
DMG="$OUT/Anarchia.dmg"
STAGE=$(mktemp -d); cp -R "$APP" "$STAGE/"; ln -s /Applications "$STAGE/Applications"
# hdiutil fails now and then on build Macs ("Resource busy" while the image is attached by a
# background service): that's what failed whole builds of unchanged code. Retry, and show why.
rm -f "$DMG"
for i in 1 2 3 4 5; do
  if hdiutil create -volname Anarchia -srcfolder "$STAGE" -ov -format UDZO "$DMG"; then break; fi
  echo "hdiutil failed (try $i of 5), retrying"
  [ "$i" = 5 ] && exit 1
  rm -f "$DMG"; sleep $((i * 5))
done
echo "Done: $DMG (open it and drag Anarchia to Applications)."
echo "Not signed with an Apple developer ID: the first time, right-click Anarchia > Open (or allow it in"
echo "System Settings > Privacy & Security), since macOS doesn't know who made it."
