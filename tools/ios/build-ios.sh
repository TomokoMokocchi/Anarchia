#!/usr/bin/env bash
# iOS build. Produces BOTH:
#   dist/Anarchia-simulator.app.zip  — a simulator build (for `xcrun simctl`/Simulator testing), and
#   dist/Anarchia.ipa                — an UNSIGNED device .ipa for production/sideloading.
#
# Run on a Mac with Rust (rustup) and Xcode:
#   bash tools/ios/build-ios.sh
#
# The .ipa is unsigned: install it with a sideloader that re-signs (AltStore / Sideloadly), or set
# SIGN=1 with an Apple Developer certificate + provisioning profile in Codemagic's code-signing
# settings to export a signed .ipa (see docs/ios.md). Build just one with STAGE=sim or STAGE=device.
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT=$PWD
PROFILE=${PROFILE:-release}
STAGE=${STAGE:-both}            # both | sim | device
mkdir -p "$ROOT/dist"

build_lib() { # $1 = rust target
  echo "== rust target $1"
  rustup target add "$1"
  echo "== cargo (static library) for $1"
  if [ "$PROFILE" = "release" ]; then
    cargo build --release -p anarchia-ios --target "$1"
  else
    cargo build -p anarchia-ios --target "$1"
  fi
}

gen_project() {
  echo "== xcodegen"
  if ! command -v xcodegen >/dev/null; then brew install xcodegen; fi
  xcodegen generate --spec tools/ios/project.yml --project tools/ios
}

# ---- simulator .app (for emulator tests) ----
build_sim() {
  local TARGET=aarch64-apple-ios-sim
  build_lib "$TARGET"
  gen_project
  echo "== xcodebuild (simulator, unsigned)"
  # The Rust lib is arm64 sim only (aarch64-apple-ios-sim); pin xcodebuild to arm64 so it doesn't
  # also try to link an x86_64 slice (the CI runner is Apple Silicon, arm64 simulators only).
  xcodebuild \
    -project tools/ios/Anarchia.xcodeproj -scheme Anarchia -configuration Release \
    -sdk iphonesimulator -derivedDataPath "$ROOT/build-sim" \
    ARCHS=arm64 ONLY_ACTIVE_ARCH=YES \
    ANARCHIA_LIB_DIR="$ROOT/target/$TARGET/$PROFILE" \
    CODE_SIGNING_ALLOWED=NO build
  local APP="$ROOT/build-sim/Build/Products/Release-iphonesimulator/Anarchia.app"
  ( cd "$(dirname "$APP")" && rm -f "$ROOT/dist/Anarchia-simulator.app.zip" && zip -qry "$ROOT/dist/Anarchia-simulator.app.zip" "Anarchia.app" )
  echo "Done: dist/Anarchia-simulator.app.zip"
}

# ---- device .ipa (production / sideload) ----
build_device() {
  local TARGET=aarch64-apple-ios
  build_lib "$TARGET"
  gen_project
  local ARCHIVE="$ROOT/build-ios/Anarchia.xcarchive"
  echo "== xcodebuild archive (device${SIGN:+, signed})"
  # Unsigned by default (CODE_SIGNING_ALLOWED=NO); with SIGN=1 let Xcode use the Codemagic creds.
  local SIGN_FLAGS="CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY= PROVISIONING_PROFILE_SPECIFIER="
  [ "${SIGN:-0}" = "1" ] && SIGN_FLAGS=""
  xcodebuild \
    -project tools/ios/Anarchia.xcodeproj -scheme Anarchia -configuration Release \
    -sdk iphoneos -derivedDataPath "$ROOT/build-ios" \
    -archivePath "$ARCHIVE" \
    ARCHS=arm64 ONLY_ACTIVE_ARCH=NO \
    ANARCHIA_LIB_DIR="$ROOT/target/$TARGET/$PROFILE" \
    $SIGN_FLAGS archive
  if [ "${SIGN:-0}" = "1" ]; then
    echo "== xcodebuild -exportArchive (signed .ipa)"
    xcodebuild -exportArchive -archivePath "$ARCHIVE" \
      -exportPath "$ROOT/dist" -exportOptionsPlist tools/ios/ExportOptions.plist
    # exportArchive names it after the scheme; normalise to Anarchia.ipa.
    [ -f "$ROOT/dist/Anarchia.ipa" ] || mv "$ROOT"/dist/*.ipa "$ROOT/dist/Anarchia.ipa" 2>/dev/null || true
  else
    echo "== package unsigned .ipa (Payload/Anarchia.app)"
    local APP="$ARCHIVE/Products/Applications/Anarchia.app"
    rm -rf "$ROOT/build-ios/Payload" "$ROOT/dist/Anarchia.ipa"
    mkdir -p "$ROOT/build-ios/Payload"
    cp -R "$APP" "$ROOT/build-ios/Payload/"
    ( cd "$ROOT/build-ios" && zip -qry "$ROOT/dist/Anarchia.ipa" "Payload" )
  fi
  echo "Done: dist/Anarchia.ipa"
}

case "$STAGE" in
  sim) build_sim ;;
  device) build_device ;;
  both) build_sim; build_device ;;
  *) echo "unknown STAGE=$STAGE (use both|sim|device)"; exit 1 ;;
esac
