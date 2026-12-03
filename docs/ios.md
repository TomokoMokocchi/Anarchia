# iOS (plan)

Status: queued. Nothing here can be built or tested from Windows: iOS builds need Xcode on a Mac
(Codemagic's Mac machines, see `codemagic.yaml`).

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
