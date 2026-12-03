# iOS

Status: **builds green on Codemagic** (2026-12-03). The `ios-app` workflow compiles the Rust static
library and the Objective-C glue, links, and produces a device `.ipa` plus an arm64 simulator
`.app.zip`. Nothing here can be built from Windows — iOS builds need Xcode on a Mac (Codemagic's Mac
machines, see `codemagic.yaml`). Not yet exercised on a real device/simulator beyond compiling; the
`.ipa` is unsigned (sideload with AltStore/TrollStore/Sideloadly, or set `SIGN=1`).

## Done so far

- **Platform split.** The desktop-only crates (`xcap`, `rfd`, `arboard`, `sysinfo`, `wry`, `nokhwa`)
  are now excluded from iOS as well as Android (`apps/reaper-desktop/Cargo.toml`), and every place
  that used them (`platform.rs`, `media.rs`, `embed.rs`, `ui_chat.rs`) has an iOS stub. `keyring`
  (Keychain, `apple-native`) is kept so "remember my passphrase" works.
- **Lifecycle + presence (matches Android).** `platform::ios` tracks "on screen"; the glue calls
  `ios_set_foreground(bool)` from `UIApplicationDidBecomeActive`/`DidEnterBackground`, so the user
  shows offline in the background and returns to their chosen status in the foreground — the mirror
  of Android's `onPause`/`onResume`.
- **"Won't receive while closed" notice.** On entering the background, Anarchia posts a silent local
  notification (throttled) that a closed iPhone app can't receive peer-to-peer messages or pings.
  Settings also carries a standing note (`ui_settings.rs`).
- **Entry point + glue.** `reaper_desktop::ios_main()` runs eframe/winit; the `anarchia-ios` crate
  (`apps/anarchia-ios`, a `staticlib`) exports the `anarchia_ios_*` FFI; the Objective-C glue
  (`tools/ios/AnarchiaGlue.m`, `main.m`) wires lifecycle and provides `anarchia_ios_notify`
  (UNUserNotificationCenter, silent) — the structural mirror of Android's Java bridge.
- **Native features.** `platform.rs` routes each phone feature to the glue, so iOS drives the same
  code paths as Android:
  - **Microphone** — `AVAudioSession` permission (`anarchia_ios_mic`).
  - **File / photo / camera-photo picker** — `UIDocumentPickerViewController`, `PHPickerViewController`,
    `UIImagePickerController`; the chosen file is copied into the sandbox and polled by `poll_pick`.
  - **Save** — writes into Documents (visible in the Files app) and returns the path.
  - **Camera for calls** — `AVCaptureSession` hands JPEG frames to Rust exactly like Android's
    `CamCapture`, so `media::Camera` works unchanged.
  - **Web window** — a full-screen `WKWebView` for cloud sign-in and the media player, driven by
    `open_web`/`web_open`/`close_sign_in`.
- **Build pipeline.** `tools/ios/project.yml` (XcodeGen) + `tools/ios/build-ios.sh` + the `ios-app`
  workflow in `codemagic.yaml` build **both** a device **`.ipa`** (production; unsigned by default, so
  install it with a sideloader like AltStore/Sideloadly — or set `SIGN=1` with an Apple Developer
  cert + provisioning profile in Codemagic for a signed `.ipa`) **and** a simulator `.app.zip` (for
  `simctl`/Simulator testing). The `sysinfo` crate pulled in by arti didn't compile for iOS; a
  vendored copy under `third_party/sysinfo-0.38.4` gates the one offending method off (see the root
  `Cargo.toml` `[patch]`).
- **Green build (2026-12-03).** Walls cleared to get `ios-app` passing: eframe uses the **wgpu**
  (Metal) renderer on iOS (glow/glutin don't build there); a vendored `eframe-0.27.2` fixes its
  iOS `run.rs`; `App::on_exit` is cfg-split (glow takes `Option<&glow::Context>`, wgpu takes
  nothing); the Xcode deployment target is **15.0** (Xcode 27 drops 13/14); `AnarchiaGlue.m` got a
  forward declaration and an ARC `__bridge` cast; and `build-ios.sh` pins `ARCHS=arm64` so xcodebuild
  doesn't try to link an x86_64 slice the arm64 Rust lib can't satisfy.

## Still stubbed

- **Background refresh** (`BGAppRefreshTask`, to run the Rust `bg_check` while closed) — the
  closed-app warning covers the gap for now.
- **Screen share** (ReplayKit) — needs a broadcast-extension target; `media::list_sources` returns
  empty on iOS so it isn't offered.

## Next (on a Mac, via Codemagic)

1. Run the `.ipa`/simulator build on a real device/simulator and shake out the Objective-C glue
   (first-cut native code) against actual runtime behaviour.
2. Add background refresh, then screen share (ReplayKit).
3. A signed device `.ipa`: add an Apple Developer account's certificate + provisioning profile to
   Codemagic and build with `SIGN=1` (exports via `tools/ios/ExportOptions.plist`).

## What carries over unchanged

The engine (`reaper-core`, `reaper-node`, `reaper-cloud`, `reaper-tor`, `reaper-media`) is plain Rust
with no platform code, as on Android. Tor (arti) and the cloud code run on iOS as they are.

## The app

- **A "mobile" platform layer.** Today the desktop app's platform code is split
  `android` / `not(android)`. The desktop-only crates (`xcap` screen capture, `rfd` file dialogs,
  `wry` web view, `nokhwa` camera, `sysinfo`) don't build for iOS, so that split becomes
  `mobile` (Android + iOS) / `desktop`, and each Android piece gets an iOS twin:
  - photo/file picking: `PHPickerViewController` / `UIDocumentPickerViewController`
  - camera in calls: `AVCaptureSession` (frames handed over like `CamCapture.java` does)
  - screen share: ReplayKit (a broadcast extension; later)
  - web view for video players and sign-in: `WKWebView` in a sheet (like the Android WebView dialog)
  - microphone permission: `AVAudioSession.requestRecordPermission`
  - notifications: `UNUserNotificationCenter`, and `BGAppRefreshTask` for the background check
    (the same Rust `bg_check` as Android's 15-minute job)
  The Objective-C/Swift side is small glue, called from Rust through `objc2`, the way Android's is
  called through JNI.
- **The window:** eframe/winit already support iOS (`UIApplicationMain` via winit). Keyboard and safe
  areas reuse the phone layout Android has.
- **Packaging:** an Xcode project (generated with XcodeGen from a `project.yml`, so it stays readable)
  that links the Rust static library for `aarch64-apple-ios`, plus the app icon, Info.plist
  (camera / microphone / photo / local network usage texts) and background-refresh setting.

## Build pipeline (Codemagic)

An `ios-app` workflow next to `mac-app` in `codemagic.yaml`:
`rustup target add aarch64-apple-ios` → `cargo build --release --target aarch64-apple-ios -p
anarchia-ios` (static lib) → `xcodegen` → `xcodebuild archive` → `.ipa`. Signing needs an Apple
Developer account (certificate + provisioning profile stored in Codemagic's code-signing settings);
without one, Codemagic can still build for the simulator to prove it compiles.

## Order

1. Split platform code into mobile/desktop; make the app compile for `aarch64-apple-ios` with stubs.
2. `anarchia-ios` crate (static lib entry point) + XcodeGen project + the Codemagic workflow
   (simulator build first).
3. iOS glue, one piece at a time: picker, microphone, notifications/background refresh, camera,
   web view, then screen share.
