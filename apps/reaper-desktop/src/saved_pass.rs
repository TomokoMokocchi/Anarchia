//! "Remember my passphrase on this device" (opt-in). The passphrase is kept by the system's own
//! secret store, never in a plain file: Windows Credential Manager, the macOS Keychain, the
//! Secret Service on Linux, Android's Keystore (it encrypts; only the encrypted bytes are in the
//! app's private folder). Anyone who can use this device's account can then open Anarchia.
use std::path::Path;

/// Which data folder (ANARCHIA_DATA can point elsewhere): each has its own saved passphrase.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn account(dir: &Path) -> String { format!("data-{}", &blake3::hash(dir.to_string_lossy().as_bytes()).to_hex()[..16]) }
#[cfg_attr(target_os = "android", allow(dead_code))]
const SERVICE: &str = "Anarchia";

/// The keyring is called on a thread of its own (some stores block or run their own runtime).
#[cfg(not(target_os = "android"))]
fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> { std::thread::spawn(f).join().ok() }

/// The saved passphrase, if there is one (and it can be read).
pub fn load(dir: &Path) -> Option<String> {
    #[cfg(target_os = "android")]
    {
        let blob = std::fs::read(dir.join("saved-pass.bin")).ok()?;
        let plain = crate::platform::keystore(false, &blob)?;
        String::from_utf8(plain).ok()
    }
    #[cfg(not(target_os = "android"))]
    {
        let a = account(dir);
        on_thread(move || keyring::Entry::new(SERVICE, &a).ok()?.get_password().ok()).flatten()
    }
}

/// Save it (replacing an older one). Err = this device can't keep it.
pub fn save(dir: &Path, pass: &str) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let blob = crate::platform::keystore(true, pass.as_bytes()).ok_or_else(|| "Android's Keystore didn't take it".to_string())?;
        let tmp = dir.join("saved-pass.tmp");
        std::fs::write(&tmp, blob).and_then(|_| std::fs::rename(&tmp, dir.join("saved-pass.bin"))).map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        let (a, p) = (account(dir), pass.to_string());
        on_thread(move || keyring::Entry::new(SERVICE, &a).and_then(|e| e.set_password(&p)).map_err(|e| e.to_string())).unwrap_or_else(|| Err("the system's secret store stopped".into()))
    }
}

/// Forget it.
pub fn forget(dir: &Path) {
    #[cfg(target_os = "android")]
    {
        let _ = std::fs::remove_file(dir.join("saved-pass.bin"));
        crate::platform::keystore_forget();
    }
    #[cfg(not(target_os = "android"))]
    {
        let a = account(dir);
        let _ = on_thread(move || { if let Ok(e) = keyring::Entry::new(SERVICE, &a) { let _ = e.delete_credential(); } });
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    /// Round trip through Windows Credential Manager (a throwaway entry, removed again).
    #[test]
    fn save_load_forget() {
        let dir = std::env::temp_dir().join(format!("anarchia-saved-pass-test-{}", std::process::id()));
        super::save(&dir, "correct horse battery").unwrap();
        assert_eq!(super::load(&dir).as_deref(), Some("correct horse battery"));
        super::save(&dir, "changed passphrase").unwrap();
        assert_eq!(super::load(&dir).as_deref(), Some("changed passphrase"));
        super::forget(&dir);
        assert_eq!(super::load(&dir), None);
    }
}
