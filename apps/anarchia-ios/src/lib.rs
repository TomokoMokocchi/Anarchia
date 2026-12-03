//! iOS FFI entry points. The Xcode project (see `tools/ios/`) links this static library:
//!
//! - `main.m` calls `anarchia_ios_main()` to start the app (winit runs `UIApplicationMain`; it never
//!   returns).
//! - `AnarchiaGlue.m` observes `UIApplication` lifecycle notifications and calls
//!   `anarchia_ios_foreground()` / `anarchia_ios_background()`, which drive presence exactly like
//!   Android's `onResume`/`onPause` do.
//! - `AnarchiaGlue.m` also *provides* `anarchia_ios_notify(title, body)` (UNUserNotificationCenter);
//!   reaper-desktop declares it `extern "C"` and calls it, and it is resolved at the final Xcode link.
//!
//! These wrappers live here, in the static-library crate itself, so the linker never discards the
//! `#[no_mangle]` symbols (it can drop unreferenced symbols that come from a dependency rlib).

/// Start the app. Never returns — the UIKit run loop takes over.
#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn anarchia_ios_main() {
    reaper_desktop::ios_main();
}

/// The app became active (came to the foreground): back to the user's chosen status.
#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn anarchia_ios_foreground() {
    let _ = std::panic::catch_unwind(|| reaper_desktop::ios_set_foreground(true));
}

/// The app entered the background: present the user as offline and warn them they won't receive
/// peer-to-peer messages or pings while Anarchia is closed.
#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn anarchia_ios_background() {
    let _ = std::panic::catch_unwind(|| reaper_desktop::ios_set_foreground(false));
}
