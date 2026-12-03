#!/usr/bin/env bash
# iOS simulator build: proves the app compiles and links for iOS. No Apple Developer account needed
# (simulator builds aren't signed). Run on a Mac with Rust (rustup) and Xcode:
#   bash tools/ios/build-ios.sh
# Produces build/Build/Products/Release-iphonesimulator/Anarchia.app.
#
# A real device .ipa needs a signing certificate + provisioning profile (an Apple Developer account),
# stored in Codemagic's code-signing settings, and TARGET=aarch64-apple-ios with `-sdk iphoneos`.
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT=$PWD
TARGET=${TARGET:-aarch64-apple-ios-sim}
PROFILE=${PROFILE:-release}

echo "== rust target $TARGET"
rustup target add "$TARGET"

echo "== cargo (static library)"
if [ "$PROFILE" = "release" ]; then
  cargo build --release -p anarchia-ios --target "$TARGET"
else
  cargo build -p anarchia-ios --target "$TARGET"
fi
export ANARCHIA_LIB_DIR="$ROOT/target/$TARGET/$PROFILE"

echo "== xcodegen"
if ! command -v xcodegen >/dev/null; then brew install xcodegen; fi
xcodegen generate --spec tools/ios/project.yml --project tools/ios

echo "== xcodebuild (simulator, unsigned)"
SDK=iphonesimulator
[ "$TARGET" = "aarch64-apple-ios" ] && SDK=iphoneos
xcodebuild \
  -project tools/ios/Anarchia.xcodeproj \
  -scheme Anarchia \
  -configuration Release \
  -sdk "$SDK" \
  -derivedDataPath "$ROOT/build" \
  ANARCHIA_LIB_DIR="$ANARCHIA_LIB_DIR" \
  CODE_SIGNING_ALLOWED=NO \
  build

echo "Done: build/Build/Products/Release-${SDK}/Anarchia.app"
